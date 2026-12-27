//! Plugins start and stop one instance of what a lock stands for, such as a simulator.
//! A plugin is an executable, or one compiled into maitred (`builtin:<name>`), which runs
//! the same way as `maitred builtin <name> <action>`.
//!
//! `<plugin> acquire` starts the instance for slot `MAITRED_SLOT` and prints JSON
//! `{"handle": "...", "env": {...}, "message": "..."}`. `<plugin> release` stops the instance
//! named by `MAITRED_HANDLE`. `<plugin> reconcile` stops every instance not listed in
//! `MAITRED_HANDLES`, one per line.

use std::collections::BTreeMap;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::config::PluginRef;

/// Creating and booting a fresh iOS simulator takes a minute or two on a busy Mac.
const PLUGIN_TIMEOUT: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_millis(200);

#[derive(Debug, Default, Deserialize)]
pub struct Acquired {
    pub handle: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub message: Option<String>,
}

pub fn acquire(plugin: &PluginRef, env: &BTreeMap<String, String>) -> Result<Acquired> {
    let stdout = call(plugin, "acquire", env)?;
    if stdout.trim().is_empty() {
        return Ok(Acquired::default());
    }
    serde_json::from_str(&stdout).context("plugin printed something other than JSON")
}

pub fn release(plugin: &PluginRef, env: &BTreeMap<String, String>) -> Result<()> {
    call(plugin, "release", env).map(|_| ())
}

pub fn reconcile(plugin: &PluginRef, env: &BTreeMap<String, String>) -> Result<()> {
    call(plugin, "reconcile", env).map(|_| ())
}

fn command(plugin: &PluginRef, action: &str) -> Result<Command> {
    let command = match plugin {
        PluginRef::Executable(path) => {
            let mut command = Command::new(path);
            command.arg(action);
            command
        }
        PluginRef::Builtin(name) => {
            let mut command = Command::new(std::env::current_exe()?);
            command.args(["builtin", name, action]);
            command
        }
    };
    Ok(command)
}

fn describe(plugin: &PluginRef) -> String {
    match plugin {
        PluginRef::Executable(path) => path.display().to_string(),
        PluginRef::Builtin(name) => format!("builtin:{name}"),
    }
}

/// Runs the plugin and returns its stdout. Its stderr goes to the daemon's log.
fn call(plugin: &PluginRef, action: &str, env: &BTreeMap<String, String>) -> Result<String> {
    let name = describe(plugin);
    let mut child = command(plugin, action)?
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("starting {name}"))?;
    let deadline = Instant::now() + PLUGIN_TIMEOUT;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if Instant::now() > deadline {
            child.kill().ok();
            bail!("{name} {action} did not finish in {PLUGIN_TIMEOUT:?}");
        }
        thread::sleep(POLL_INTERVAL);
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!("{name} {action} failed: {}", output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
