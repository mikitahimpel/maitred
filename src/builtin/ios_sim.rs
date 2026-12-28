//! A fixed pool of iOS simulators, one per slot, named `<prefix>-<slot>`. Tasks reuse the
//! pool instead of cloning a simulator each, which is what fills CoreSimulator's disk.
//!
//! Settings, from the lock's `env` table:
//! - `MAITRED_SIM_DEVICE_TYPE`: device type name; default the newest "iPhone … Pro"
//! - `MAITRED_SIM_RUNTIME`: runtime identifier; default the newest available iOS runtime
//! - `MAITRED_SIM_PREFIX`: name prefix of the pool's devices; default `maitred-sim`
//! - `MAITRED_SIM_KEEP`: regex of device names that reconcile leaves running
//! - `MAITRED_SIM_ERASE`: `1` erases a simulator's apps and data when it is released

use std::env;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::{Value, json};

const DEFAULT_PREFIX: &str = "maitred-sim";

pub fn run(action: &str) -> Result<()> {
    match action {
        "acquire" => acquire(),
        "release" => release(),
        "reconcile" => reconcile(),
        "purge" => purge(),
        _ => bail!("ios-sim: unknown action {action}"),
    }
}

struct Device {
    udid: String,
    name: String,
    booted: bool,
}

fn prefix() -> String {
    env::var("MAITRED_SIM_PREFIX").unwrap_or_else(|_| DEFAULT_PREFIX.to_string())
}

fn acquire() -> Result<()> {
    let slot = env::var("MAITRED_SLOT").context("MAITRED_SLOT is not set")?;
    let name = format!("{}-{slot}", prefix());
    let existing = devices()?.into_iter().find(|device| device.name == name);
    let udid = match existing {
        Some(device) => device.udid,
        None => create(&name)?,
    };
    // -b boots the device if needed and returns once it has finished booting.
    simctl(&["bootstatus", &udid, "-b"])?;
    let message = format!(
        "Simulator {name} ({udid}) is booted for this task. Use only this one: \
         xcodebuild -destination id={udid}, agent-device with --udid {udid}, \
         xcrun simctl … {udid}."
    );
    let output = json!({
        "handle": udid,
        "env": { "MAITRED_SIM_UDID": udid, "MAITRED_SIM_NAME": name },
        "message": message,
    });
    println!("{output}");
    Ok(())
}

fn create(name: &str) -> Result<String> {
    let device_type = match env::var("MAITRED_SIM_DEVICE_TYPE") {
        Ok(device_type) => device_type,
        Err(_) => newest_pro_iphone()?,
    };
    let runtime = match env::var("MAITRED_SIM_RUNTIME") {
        Ok(runtime) => runtime,
        Err(_) => newest_ios_runtime()?,
    };
    eprintln!("ios-sim: creating {name} ({device_type}, {runtime})");
    let udid = simctl(&["create", name, &device_type, &runtime])?;
    Ok(udid.trim().to_string())
}

fn release() -> Result<()> {
    let handle = env::var("MAITRED_HANDLE").unwrap_or_default();
    if handle.is_empty() {
        return Ok(());
    }
    shutdown(&handle);
    let erase = env::var("MAITRED_SIM_ERASE").is_ok_and(|value| value == "1");
    if erase {
        simctl(&["erase", &handle])?;
    }
    Ok(())
}

/// Shuts down every booted simulator that maitred did not hand out.
fn reconcile() -> Result<()> {
    let handles = env::var("MAITRED_HANDLES").unwrap_or_default();
    let keep = match env::var("MAITRED_SIM_KEEP") {
        Ok(pattern) if !pattern.is_empty() => Some(Regex::new(&pattern)?),
        _ => None,
    };
    for device in devices()?.into_iter().filter(|device| device.booted) {
        let handed_out = handles.lines().any(|handle| handle == device.udid);
        let kept = keep
            .as_ref()
            .is_some_and(|keep| keep.is_match(&device.name));
        if handed_out || kept {
            continue;
        }
        eprintln!(
            "ios-sim: shutting down untracked simulator {} ({})",
            device.name, device.udid
        );
        shutdown(&device.udid);
    }
    Ok(())
}

/// Deletes the pool's simulators.
pub fn purge() -> Result<()> {
    let pool_prefix = format!("{}-", prefix());
    let pool = devices()?
        .into_iter()
        .filter(|device| device.name.starts_with(&pool_prefix));
    for device in pool {
        shutdown(&device.udid);
        simctl(&["delete", &device.udid])?;
        println!("deleted simulator {}", device.name);
    }
    Ok(())
}

/// A device that is already shut down makes simctl fail; that is fine here.
fn shutdown(udid: &str) {
    let _ = simctl(&["shutdown", udid]);
}

fn devices() -> Result<Vec<Device>> {
    let list = simctl_json(&["list", "devices", "--json"])?;
    let mut found = Vec::new();
    let Some(runtimes) = list["devices"].as_object() else {
        return Ok(found);
    };
    for device in runtimes.values().filter_map(Value::as_array).flatten() {
        if device["isAvailable"].as_bool() != Some(true) {
            continue;
        }
        found.push(Device {
            udid: device["udid"].as_str().unwrap_or_default().to_string(),
            name: device["name"].as_str().unwrap_or_default().to_string(),
            booted: device["state"].as_str() == Some("Booted"),
        });
    }
    Ok(found)
}

fn newest_ios_runtime() -> Result<String> {
    let list = simctl_json(&["list", "runtimes", "--json"])?;
    let runtimes = list["runtimes"].as_array().cloned().unwrap_or_default();
    let ios = runtimes.iter().filter(|runtime| {
        runtime["isAvailable"].as_bool() == Some(true) && runtime["platform"] == "iOS"
    });
    let newest = ios.max_by_key(|runtime| version_key(runtime["version"].as_str()));
    let identifier = newest.and_then(|runtime| runtime["identifier"].as_str());
    identifier
        .map(str::to_string)
        .context("no iOS simulator runtime is installed")
}

fn newest_pro_iphone() -> Result<String> {
    let pro_iphone = Regex::new(r"^iPhone .*Pro$")?;
    let list = simctl_json(&["list", "devicetypes", "--json"])?;
    let types = list["devicetypes"].as_array().cloned().unwrap_or_default();
    let pros = types
        .iter()
        .filter(|t| pro_iphone.is_match(t["name"].as_str().unwrap_or("")));
    let newest = pros.max_by_key(|t| t["minRuntimeVersion"].as_u64().unwrap_or(0));
    let name = newest.and_then(|device_type| device_type["name"].as_str());
    name.map(str::to_string)
        .context("no iPhone Pro device type is available")
}

/// "27.2.1" sorts as [27, 2, 1].
fn version_key(version: Option<&str>) -> Vec<u32> {
    let parts = version.unwrap_or("").split('.');
    parts.map(|part| part.parse().unwrap_or(0)).collect()
}

fn simctl_json(args: &[&str]) -> Result<Value> {
    let output = simctl(args)?;
    serde_json::from_str(&output).context("reading simctl's JSON")
}

/// Runs `xcrun simctl` and returns its stdout; its stderr goes to the daemon's log.
fn simctl(args: &[&str]) -> Result<String> {
    let output = Command::new("xcrun")
        .arg("simctl")
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::inherit())
        .output()
        .context("running xcrun simctl")?;
    if !output.status.success() {
        bail!("xcrun simctl {} failed: {}", args.join(" "), output.status);
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_sort_numerically() {
        assert!(version_key(Some("27.10")) > version_key(Some("27.2")));
        assert!(version_key(Some("27.2.1")) > version_key(Some("27.2")));
    }
}
