//! Runs plugins, the programs that start and stop one instance of what a lock stands for,
//! such as a simulator. The protocol is in the `maitred-plugin` crate; maitred knows a plugin
//! only as a program that speaks it.

use std::collections::BTreeMap;
use std::env;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use maitred_plugin::{Instance, action};

use crate::config::PluginRef;

/// Creating and booting a fresh iOS simulator takes a minute or two on a busy Mac.
const PLUGIN_TIMEOUT: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_millis(200);

pub fn acquire(plugin: &PluginRef, env: &BTreeMap<String, String>) -> Result<Instance> {
    let stdout = call(plugin, action::ACQUIRE, env)?;
    if stdout.trim().is_empty() {
        return Ok(Instance::default());
    }
    serde_json::from_str(&stdout).context("plugin printed something other than JSON")
}

pub fn release(plugin: &PluginRef, env: &BTreeMap<String, String>) -> Result<()> {
    call(plugin, action::RELEASE, env).map(|_| ())
}

pub fn reconcile(plugin: &PluginRef, env: &BTreeMap<String, String>) -> Result<()> {
    call(plugin, action::RECONCILE, env).map(|_| ())
}

pub fn purge(plugin: &PluginRef, env: &BTreeMap<String, String>) -> Result<()> {
    call(plugin, action::PURGE, env).map(|_| ())
}

/// The plugin's executable. A bare name is looked up next to maitred first: the daemon runs
/// under launchd with a short PATH, and installs put both programs in one folder.
pub fn program(plugin: &PluginRef) -> Result<PathBuf> {
    let name = match plugin {
        PluginRef::Path(path) => return Ok(path.clone()),
        PluginRef::Command(name) => name,
    };
    let own_dir = env::current_exe()?.parent().map(PathBuf::from);
    let path = env::var_os("PATH").unwrap_or_default();
    let dirs = own_dir.into_iter().chain(env::split_paths(&path));
    let mut candidates = dirs.map(|dir| dir.join(name));
    let found = candidates.find(|candidate| candidate.is_file());
    found.with_context(|| format!("no plugin program {name} next to maitred or on PATH"))
}

/// Runs the plugin and returns its stdout. Its stderr goes to the daemon's log.
fn call(plugin: &PluginRef, action: &str, env: &BTreeMap<String, String>) -> Result<String> {
    let program = program(plugin)?;
    let name = program.display().to_string();
    let mut child = Command::new(&program)
        .arg(action)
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
