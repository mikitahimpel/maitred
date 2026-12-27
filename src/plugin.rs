//! Resource plugins: executables that start and stop one instance of a resource.
//!
//! `<plugin> acquire` starts the instance for slot `MAITRED_SLOT` and prints JSON
//! `{"handle": "...", "env": {...}, "message": "..."}`. `<plugin> release` stops the instance
//! named by `MAITRED_HANDLE`. `<plugin> reconcile` stops every instance not listed in
//! `MAITRED_HANDLES`, one per line.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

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

pub fn acquire(plugin: &Path, env: &BTreeMap<String, String>) -> Result<Acquired> {
    let stdout = call(plugin, "acquire", env)?;
    if stdout.trim().is_empty() {
        return Ok(Acquired::default());
    }
    serde_json::from_str(&stdout).context("plugin printed something other than JSON")
}

pub fn release(plugin: &Path, env: &BTreeMap<String, String>) -> Result<()> {
    call(plugin, "release", env).map(|_| ())
}

pub fn reconcile(plugin: &Path, env: &BTreeMap<String, String>) -> Result<()> {
    call(plugin, "reconcile", env).map(|_| ())
}

/// Runs the plugin and returns its stdout. Its stderr goes to the daemon's log.
fn call(plugin: &Path, action: &str, env: &BTreeMap<String, String>) -> Result<String> {
    let mut child = Command::new(plugin)
        .arg(action)
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("starting {}", plugin.display()))?;
    let deadline = Instant::now() + PLUGIN_TIMEOUT;
    loop {
        if child.try_wait()?.is_some() {
            break;
        }
        if Instant::now() > deadline {
            child.kill().ok();
            bail!(
                "{} {action} did not finish in {PLUGIN_TIMEOUT:?}",
                plugin.display()
            );
        }
        thread::sleep(POLL_INTERVAL);
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!("{} {action} failed: {}", plugin.display(), output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
