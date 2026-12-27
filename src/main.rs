mod client;
mod config;
mod daemon;
mod hook;
mod paths;
mod plugin;
mod protocol;
mod shim;
mod slot;
mod system;

use std::env;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};

use crate::config::Config;
use crate::protocol::{AcquireRequest, Request, Response, Status};

const BINARY_NAME: &str = "maitred";

/// Seats agents' heavy work on this Mac: a fixed number of slots per resource,
/// and no new slot while memory runs short.
#[derive(Parser)]
#[command(name = BINARY_NAME, version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run a command once a slot of RESOURCE is free; the slot is freed when it exits.
    Run {
        resource: String,
        #[arg(long)]
        task: Option<String>,
        #[arg(last = true, required = true)]
        command: Vec<OsString>,
    },
    /// Take a slot of RESOURCE for this agent until `release` or until the agent exits.
    Acquire {
        resource: String,
        #[arg(long)]
        task: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Give back this agent's slot of RESOURCE.
    Release { resource: String },
    /// Show slots, their holders and who waits.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Stop (SIGSTOP) a task's processes: a task name or an owner pid.
    Pause { target: String },
    /// Continue a paused task.
    Resume { target: String },
    /// Run the daemon in the foreground (other commands start it when needed).
    Daemon,
    /// Stop the daemon.
    Stop,
    /// Claude Code PreToolUse hook: reads the hook's JSON on stdin.
    Hook,
    /// Link the configured shims to maitred.
    Shims {
        #[arg(long)]
        dir: Option<PathBuf>,
    },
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
    let config = Config::load()?;
    match command {
        Command::Run {
            resource,
            task,
            command,
        } => {
            let (program, args) = command.split_first().expect("clap requires a command");
            slot::run(
                &resource,
                client::task_label(task),
                Path::new(program),
                args,
            )
        }
        Command::Acquire {
            resource,
            task,
            json,
        } => acquire(&config, resource, task, json),
        Command::Release { resource } => release(&config, resource),
        Command::Status { json } => status(json),
        Command::Pause { target } => signal(Request::Pause { target }),
        Command::Resume { target } => signal(Request::Resume { target }),
        Command::Daemon => daemon::run(config).map(|_| ExitCode::SUCCESS),
        Command::Stop => stop(),
        Command::Hook => hook::run(&config),
        Command::Shims { dir } => {
            let dir = dir.unwrap_or_else(|| paths::home().join(".local/bin"));
            shim::install(&config, &dir).map(|_| ExitCode::SUCCESS)
        }
    }
}

fn acquire(
    config: &Config,
    resource: String,
    task: Option<String>,
    json: bool,
) -> Result<ExitCode> {
    let task = client::task_label(task);
    let owner_pid = client::resolve_owner(config);
    let request = AcquireRequest {
        resource,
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

fn release(config: &Config, resource: String) -> Result<ExitCode> {
    let owner_pid = client::resolve_owner(config);
    match client::call(&Request::Release {
        resource: resource.clone(),
        owner_pid,
    })? {
        Response::Released { released: true } => println!("released {resource}"),
        Response::Released { released: false } => println!("this agent holds no {resource}"),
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
    let pressure = status.pressure.as_deref().unwrap_or("unknown");
    let free = status
        .free_memory_percent
        .map(|f| format!(", {f}% free"))
        .unwrap_or_default();
    println!("memory: pressure {pressure}{free}\n");
    println!("{:<16} {:>7}  WAITING", "RESOURCE", "IN USE");
    for resource in &status.resources {
        let in_use = format!("{}/{}", resource.in_use, resource.capacity);
        println!(
            "{:<16} {:>7}  {}",
            resource.name,
            in_use,
            resource.waiting.join(", ")
        );
    }
    if status.leases.is_empty() {
        return;
    }
    println!(
        "\n{:<14} {:<24} {:>7} {:>5} {:>6}  {:<9} HANDLE",
        "RESOURCE", "TASK", "OWNER", "SLOT", "IDLE", "STATE"
    );
    for lease in &status.leases {
        let state = lease_state(lease.starting, lease.paused, lease.hold);
        let idle = format!("{}m", lease.idle_seconds / 60);
        let handle = lease.handle.as_deref().unwrap_or("");
        println!(
            "{:<14} {:<24} {:>7} {:>5} {:>6}  {:<9} {handle}",
            lease.resource, lease.task, lease.owner_pid, lease.slot, idle, state
        );
    }
}

fn lease_state(starting: bool, paused: bool, hold: bool) -> &'static str {
    if starting {
        return "starting";
    }
    if paused {
        return "paused";
    }
    if hold { "held" } else { "running" }
}

fn signal(request: Request) -> Result<ExitCode> {
    match client::call(&request)? {
        Response::Signalled { processes } => println!("signalled {processes} processes"),
        Response::Error { message } => bail!(message),
        other => bail!("unexpected answer: {other:?}"),
    }
    Ok(ExitCode::SUCCESS)
}

fn stop() -> Result<ExitCode> {
    let socket = paths::socket_path();
    let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&socket) else {
        println!("the daemon is not running");
        return Ok(ExitCode::SUCCESS);
    };
    client::send(&mut stream, &Request::Stop)?;
    println!("stopped the daemon");
    Ok(ExitCode::SUCCESS)
}
