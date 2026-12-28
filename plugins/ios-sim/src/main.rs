//! maitred-ios-sim: a maitred plugin that keeps a fixed pool of iOS simulators, one per slot,
//! named `<prefix>-<slot>`. Tasks reuse the pool instead of cloning a simulator each, which is
//! what fills CoreSimulator's disk.
//!
//! Settings, from the lock's `env` table in maitred's config:
//! - `MAITRED_SIM_DEVICE_TYPE`: device type name; default the newest "iPhone … Pro"
//! - `MAITRED_SIM_RUNTIME`: runtime identifier; default the newest available iOS runtime
//! - `MAITRED_SIM_PREFIX`: name prefix of the pool's devices; default `maitred-sim`
//! - `MAITRED_SIM_KEEP`: regex of device names that reconcile leaves running
//! - `MAITRED_SIM_ERASE`: `1` erases a simulator's apps and data when it is released

mod simctl;

use std::env;
use std::process::ExitCode;

use anyhow::Result;
use maitred_plugin::{Acquire, Instance, Plugin};
use regex::Regex;

const DEFAULT_PREFIX: &str = "maitred-sim";

fn main() -> ExitCode {
    let pool = match Pool::from_env() {
        Ok(pool) => pool,
        Err(error) => {
            eprintln!("ios-sim: {error:#}");
            return ExitCode::FAILURE;
        }
    };
    maitred_plugin::run("ios-sim", pool)
}

struct Pool {
    prefix: String,
    device_type: Option<String>,
    runtime: Option<String>,
    keep: Option<Regex>,
    erase: bool,
}

impl Pool {
    fn from_env() -> Result<Pool> {
        let setting = |name: &str| env::var(name).ok().filter(|value| !value.is_empty());
        let keep = setting("MAITRED_SIM_KEEP").map(|pattern| Regex::new(&pattern));
        Ok(Pool {
            prefix: setting("MAITRED_SIM_PREFIX").unwrap_or_else(|| DEFAULT_PREFIX.into()),
            device_type: setting("MAITRED_SIM_DEVICE_TYPE"),
            runtime: setting("MAITRED_SIM_RUNTIME"),
            keep: keep.transpose()?,
            erase: setting("MAITRED_SIM_ERASE").as_deref() == Some("1"),
        })
    }

    fn device_name(&self, slot: u32) -> String {
        format!("{}-{slot}", self.prefix)
    }

    fn create(&self, name: &str) -> Result<String> {
        let device_type = match &self.device_type {
            Some(device_type) => device_type.clone(),
            None => simctl::newest_pro_iphone()?,
        };
        let runtime = match &self.runtime {
            Some(runtime) => runtime.clone(),
            None => simctl::newest_ios_runtime()?,
        };
        eprintln!("ios-sim: creating {name} ({device_type}, {runtime})");
        simctl::create(name, &device_type, &runtime)
    }

    fn kept(&self, device: &simctl::Device) -> bool {
        let keep = self.keep.as_ref();
        keep.is_some_and(|keep| keep.is_match(&device.name))
    }
}

impl Plugin for Pool {
    fn acquire(&self, request: &Acquire) -> Result<Instance> {
        let name = self.device_name(request.slot);
        let existing = simctl::devices()?.into_iter().find(|d| d.name == name);
        let udid = match existing {
            Some(device) => device.udid,
            None => self.create(&name)?,
        };
        simctl::boot(&udid)?;
        let message = format!(
            "Simulator {name} ({udid}) is booted for this task. Use only this one: \
             xcodebuild -destination id={udid}, agent-device with --udid {udid}, \
             xcrun simctl … {udid}."
        );
        let mut instance = Instance::with_handle(&udid);
        instance.env.insert("MAITRED_SIM_UDID".into(), udid);
        instance.env.insert("MAITRED_SIM_NAME".into(), name);
        instance.message = Some(message);
        Ok(instance)
    }

    fn release(&self, handle: &str) -> Result<()> {
        simctl::shutdown(handle);
        if self.erase {
            simctl::erase(handle)?;
        }
        Ok(())
    }

    /// Shuts down every booted simulator that maitred did not hand out.
    fn reconcile(&self, handles: &[String]) -> Result<()> {
        let booted = simctl::devices()?
            .into_iter()
            .filter(|device| device.booted);
        for device in booted {
            let handed_out = handles.contains(&device.udid);
            if handed_out || self.kept(&device) {
                continue;
            }
            eprintln!(
                "ios-sim: shutting down untracked simulator {} ({})",
                device.name, device.udid
            );
            simctl::shutdown(&device.udid);
        }
        Ok(())
    }

    /// Deletes the pool's simulators.
    fn purge(&self) -> Result<()> {
        let pool_prefix = format!("{}-", self.prefix);
        let devices = simctl::devices()?.into_iter();
        let pool = devices.filter(|device| device.name.starts_with(&pool_prefix));
        for device in pool {
            simctl::shutdown(&device.udid);
            simctl::delete(&device.udid)?;
            eprintln!("ios-sim: deleted simulator {}", device.name);
        }
        Ok(())
    }
}
