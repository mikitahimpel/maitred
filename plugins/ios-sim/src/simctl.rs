//! `xcrun simctl`: the devices, runtimes and device types it knows, and the commands the pool
//! needs.

use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail};
use regex::Regex;
use serde_json::Value;

pub struct Device {
    pub udid: String,
    pub name: String,
    pub booted: bool,
}

/// Creates a device and returns its udid.
pub fn create(name: &str, device_type: &str, runtime: &str) -> Result<String> {
    let udid = simctl(&["create", name, device_type, runtime])?;
    Ok(udid.trim().to_string())
}

/// Boots the device if needed and returns once it has finished booting.
pub fn boot(udid: &str) -> Result<()> {
    simctl(&["bootstatus", udid, "-b"]).map(|_| ())
}

/// Erases the apps and data of a device that is shut down.
pub fn erase(udid: &str) -> Result<()> {
    simctl(&["erase", udid]).map(|_| ())
}

pub fn delete(udid: &str) -> Result<()> {
    simctl(&["delete", udid]).map(|_| ())
}

/// A device that is already shut down makes simctl fail; that is fine here.
pub fn shutdown(udid: &str) {
    let _ = simctl(&["shutdown", udid]);
}

pub fn devices() -> Result<Vec<Device>> {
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

pub fn newest_ios_runtime() -> Result<String> {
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

pub fn newest_pro_iphone() -> Result<String> {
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
