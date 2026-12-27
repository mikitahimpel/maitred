//! Running one command inside a slot: wait for it, run, give it back when the command exits.

use std::env;
use std::ffi::OsString;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Command, ExitCode, ExitStatus};

use anyhow::{Context, Result};

use crate::client;
use crate::protocol::AcquireRequest;

/// Resources the current process already holds, so a nested call does not wait on itself.
const HOLDING_VAR: &str = "MAITRED_HOLDING";

pub fn run(resource: &str, task: String, program: &Path, args: &[OsString]) -> Result<ExitCode> {
    if already_holding(resource) {
        return Err(exec(program, args)).context("running the command");
    }
    let stream = match client::connect() {
        Ok(stream) => stream,
        Err(error) => {
            // maitred must never be the reason work stops.
            eprintln!("maitred: running without a slot: {error:#}");
            return Err(exec(program, args)).context("running the command");
        }
    };
    let owner_pid = std::process::id() as i32;
    let request = AcquireRequest {
        resource: resource.into(),
        task,
        owner_pid,
        hold: false,
    };
    let (grant, stream) = client::acquire(stream, request)?;
    let status = Command::new(program)
        .args(args)
        .envs(&grant.env)
        .env(HOLDING_VAR, holding_with(resource))
        .status()
        .with_context(|| format!("running {}", program.display()));
    drop(stream);
    Ok(exit_code(status?))
}

fn already_holding(resource: &str) -> bool {
    let holding = env::var(HOLDING_VAR).unwrap_or_default();
    holding.split(',').any(|held| held == resource)
}

fn holding_with(resource: &str) -> String {
    match env::var(HOLDING_VAR) {
        Ok(holding) if !holding.is_empty() => format!("{holding},{resource}"),
        _ => resource.to_string(),
    }
}

/// Replaces this process with the command; returns only if that fails.
pub fn exec(program: &Path, args: &[OsString]) -> std::io::Error {
    Command::new(program).args(args).exec()
}

/// Shells report death by signal N as 128 + N; do the same.
fn exit_code(status: ExitStatus) -> ExitCode {
    const SIGNAL_EXIT_BASE: i32 = 128;
    let code = match (status.code(), status.signal()) {
        (Some(code), _) => code,
        (None, Some(signal)) => SIGNAL_EXIT_BASE + signal,
        (None, None) => 1,
    };
    ExitCode::from(code.clamp(0, 255) as u8)
}
