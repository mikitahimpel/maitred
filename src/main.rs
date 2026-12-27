mod admission;
mod builtin;
mod claude_settings;
mod client;
mod config;
mod daemon;
mod hook;
mod install;
mod paths;
mod plugin;
mod protocol;
mod shim;
mod slot;
mod system;

use std::env;
use std::ffi::OsString;
use std::path::Path;
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use crate::config::Config;
use crate::protocol::{AcquireRequest, LeaseStatus, Request, Response, Status};

const BINARY_NAME: &str = "maitred";

/// Locks for agents' heavy work on this Mac: each type of work runs only as many at once as
/// its lock allows, and only while the Mac has memory and CPU to spare.
#[derive(Parser)]
#[command(name = BINARY_NAME, version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a command once a LOCK is free; the lock is given back when the command exits.
    Run {
        lock: String,
        #[arg(long)]
        task: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    /// Take a LOCK for this agent until `release`, until the agent exits, or until idle.
    Acquire {
        lock: String,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Give back this agent's LOCK.
    Release { lock: String },
    /// Show the Mac's load, the locks, their holders and who waits.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Stop (SIGSTOP) a task's processes: a task name or an owner pid.
    Pause { target: String },
    /// Continue a paused task.
    Resume { target: String },
    /// Set maitred up: config, launchd agent, shims and the Claude Code hook.
    Install {
        #[arg(long)]
        no_launchd: bool,
        #[arg(long)]
        no_shims: bool,
        #[arg(long)]
        no_hook: bool,
    },
    /// Remove everything `install` set up, and the binary if install.sh put it there.
    Uninstall {
        /// Also delete the config, the daemon's files and the simulator pool.
        #[arg(long)]
        purge: bool,
    },
    /// Run the daemon in the foreground (other commands start it when needed).
    Daemon,
    /// Stop the daemon.
    Stop,
    /// Claude Code PreToolUse hook: reads the hook's JSON on stdin.
    Hook,
    /// Run a built-in plugin's action (acquire, release, reconcile, purge).
    #[command(hide = true)]
    Builtin { name: String, action: String },
}

fn main() -> ExitCode {
    let invoked_as = invoked_name();
    let result = if invoked_as == BINARY_NAME {
        dispatch(Cli::parse().command)
    } else {
        shim::run(&invoked_as)
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            eprintln!("maitred: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn invoked_name() -> String {
    let argv0 = env::args_os().next().unwrap_or_default();
    let name = Path::new(&argv0)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned());
    name.unwrap_or_else(|| BINARY_NAME.into())
}

fn dispatch(command: Command) -> Result<ExitCode> {
    let done = |result: Result<()>| result.map(|_| ExitCode::SUCCESS);
    match command {
        Command::Install {
            no_launchd,
            no_shims,
            no_hook,
        } => {
            let parts = install::Parts {
                launchd: !no_launchd,
                shims: !no_shims,
                hook: !no_hook,
            };
            return done(install::install(parts));
        }
        Command::Uninstall { purge } => return done(install::uninstall(purge)),
        Command::Builtin { name, action } => return done(builtin::run(&name, &action)),
        Command::Stop => return done(client::stop_daemon()),
        _ => {}
    }
    let config = Config::load()?;
    match command {
        Command::Run {
            lock,
            task,
            command,
        } => {
            let (program, args) = command.split_first().expect("clap requires a command");
            slot::run(&lock, client::task_label(task), Path::new(program), args)
        }
        Command::Acquire { lock, task, json } => acquire(&config, lock, task, json),
        Command::Release { lock } => release(&config, lock),
        Command::Status { json } => status(json),
        Command::Pause { target } => signal(Request::Pause { target }),
        Command::Resume { target } => signal(Request::Resume { target }),
        Command::Daemon => done(daemon::run(config)),
        Command::Hook => hook::run(&config),
        Command::Install { .. }
        | Command::Uninstall { .. }
        | Command::Builtin { .. }
        | Command::Stop => unreachable!("handled before loading the config"),
    }
}

fn acquire(config: &Config, lock: String, task: Option<String>, json: bool) -> Result<ExitCode> {
    let task = client::task_label(task);
    let owner_pid = client::resolve_owner(config);
    let request = AcquireRequest {
        lock,
        task,
        owner_pid,
        hold: true,
    };
    let (grant, _stream) = client::acquire(client::connect()?, request)?;
    if json {
        println!("{}", serde_json::to_string_pretty(&grant)?);
        return Ok(ExitCode::SUCCESS);
    }
    if let Some(message) = &grant.message {
        println!("{message}");
    }
    for (key, value) in &grant.env {
        println!("{key}={value}");
    }
    Ok(ExitCode::SUCCESS)
}

fn release(config: &Config, lock: String) -> Result<ExitCode> {
    let owner_pid = client::resolve_owner(config);
    match client::call(&Request::Release {
        lock: lock.clone(),
        owner_pid,
    })? {
        Response::Released { released: true } => println!("released {lock}"),
        Response::Released { released: false } => println!("this agent holds no {lock}"),
        other => bail!("unexpected answer: {other:?}"),
    }
    Ok(ExitCode::SUCCESS)
}

fn status(json: bool) -> Result<ExitCode> {
    let Response::Status { status } = client::call(&Request::Status)? else {
        bail!("unexpected answer to status");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&status)?);
    } else {
        print_status(&status);
    }
    Ok(ExitCode::SUCCESS)
}

fn print_status(status: &Status) {
    print_load(status);
    println!("\n{:<16} {:>7}  WAITING", "LOCK", "IN USE");
    for lock in &status.locks {
        let in_use = format!("{}/{}", lock.in_use, lock.capacity);
        println!("{:<16} {:>7}", lock.name, in_use);
        for waiter in &lock.waiting {
            println!("{:<26}{}: {}", "", waiter.task, waiter.reason);
        }
    }
    for group in &status.groups {
        println!(
            "{:<16} {:>7}  (group)",
            group.name,
            format!("{}/{}", group.in_use, group.capacity)
        );
    }
    if status.leases.is_empty() {
        return;
    }
    println!(
        "\n{:<14} {:<24} {:>7} {:>5} {:>6}  {:<9} HANDLE",
        "LOCK", "TASK", "OWNER", "SLOT", "IDLE", "STATE"
    );
    for lease in &status.leases {
        print_lease(lease);
    }
}

fn print_load(status: &Status) {
    let pressure = status.pressure.as_deref().unwrap_or("unknown");
    let free = status
        .available_memory_gb
        .map(|gb| format!("{gb:.1} GB"))
        .unwrap_or("?".into());
    let load = status
        .load_per_core
        .map(|l| format!("{l:.2}"))
        .unwrap_or("?".into());
    println!("memory: pressure {pressure}, {free} available");
    println!("cpu: load {load} per core");
    if status.reserved_memory_gb > 0.0 || status.reserved_cores > 0.0 {
        println!(
            "held for work just started: {:.1} GB, {:.1} cores",
            status.reserved_memory_gb, status.reserved_cores
        );
    }
}

fn print_lease(lease: &LeaseStatus) {
    let state = lease_state(lease);
    let idle = format!("{}m", lease.idle_seconds / 60);
    let handle = lease.handle.as_deref().unwrap_or("");
    println!(
        "{:<14} {:<24} {:>7} {:>5} {:>6}  {:<9} {handle}",
        lease.lock, lease.task, lease.owner_pid, lease.slot, idle, state
    );
}

fn lease_state(lease: &LeaseStatus) -> &'static str {
    if lease.starting {
        return "starting";
    }
    if lease.paused {
        return "paused";
    }
    if lease.hold { "held" } else { "running" }
}

fn signal(request: Request) -> Result<ExitCode> {
    match client::call(&request)? {
        Response::Signalled { processes } => println!("signalled {processes} processes"),
        Response::Error { message } => bail!(message),
        other => bail!("unexpected answer: {other:?}"),
    }
    Ok(ExitCode::SUCCESS)
}
