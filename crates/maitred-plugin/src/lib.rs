//! The interface between maitred and its plugins.
//!
//! A plugin starts and stops one instance of what a lock stands for, such as a simulator, for
//! each place the lock has. It is a program of its own: maitred runs `<plugin> <action>` with
//! the request in environment variables and reads the answer from stdout. maitred and the
//! plugins depend on this crate and on nothing of each other's.
//!
//! A plugin written in Rust implements [`Plugin`] and hands it to [`run`]:
//!
//! ```no_run
//! use maitred_plugin::{Acquire, Instance, Plugin};
//!
//! struct Echo;
//!
//! impl Plugin for Echo {
//!     fn acquire(&self, request: &Acquire) -> anyhow::Result<Instance> {
//!         Ok(Instance::with_handle(format!("echo-{}", request.slot)))
//!     }
//!     fn release(&self, _handle: &str) -> anyhow::Result<()> {
//!         Ok(())
//!     }
//! }
//!
//! fn main() -> std::process::ExitCode {
//!     maitred_plugin::run("echo", Echo)
//! }
//! ```
//!
//! A plugin in any other language follows the same protocol:
//!
//! | Action | Environment | Does |
//! |---|---|---|
//! | `acquire` | [`env::SLOT`], [`env::TASK`] | Starts the slot's instance, prints [`Instance`] as JSON |
//! | `release` | [`env::HANDLE`] | Stops that instance |
//! | `reconcile` | [`env::HANDLES`], one per line | Stops instances maitred did not hand out |
//! | `purge` | | Deletes everything the plugin created |
//!
//! Every action also gets [`env::LOCK`] and the lock's `env` table from maitred's config,
//! which is where a plugin's own settings come from. Stdout holds only the JSON; anything
//! else goes to stderr, which maitred writes to its log.

use std::collections::BTreeMap;
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Names of the variables maitred sets for a plugin.
pub mod env {
    /// The lock type's name.
    pub const LOCK: &str = "MAITRED_LOCK";
    /// The place the instance is for, from 1 to the lock's capacity.
    pub const SLOT: &str = "MAITRED_SLOT";
    /// A label for the work that asked, such as its checkout's folder name.
    pub const TASK: &str = "MAITRED_TASK";
    /// The handle `acquire` printed, for `release`.
    pub const HANDLE: &str = "MAITRED_HANDLE";
    /// The handles of every instance handed out, one per line, for `reconcile`.
    pub const HANDLES: &str = "MAITRED_HANDLES";
}

/// The actions maitred calls a plugin with.
pub mod action {
    pub const ACQUIRE: &str = "acquire";
    pub const RELEASE: &str = "release";
    pub const RECONCILE: &str = "reconcile";
    pub const PURGE: &str = "purge";
}

/// What `acquire` is asked for.
#[derive(Clone, Debug)]
pub struct Acquire {
    pub lock: String,
    pub slot: u32,
    pub task: String,
}

/// A running instance, as `acquire` reports it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Instance {
    /// Identifies the instance in later `release` and `reconcile` calls.
    pub handle: Option<String>,
    /// Set in the environment of the work that holds the lock.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// What the agent holding the lock should read, such as which simulator is theirs.
    pub message: Option<String>,
}

impl Instance {
    pub fn with_handle(handle: impl Into<String>) -> Instance {
        Instance {
            handle: Some(handle.into()),
            ..Instance::default()
        }
    }
}

/// What a plugin does. `acquire` must accept an instance that is already running: a lock
/// with `hand_over` passes a running instance on to the next holder of the same slot.
pub trait Plugin {
    fn acquire(&self, request: &Acquire) -> Result<Instance>;

    fn release(&self, handle: &str) -> Result<()>;

    /// Stops instances that maitred did not hand out. Called only with `reconcile = true`.
    fn reconcile(&self, _handles: &[String]) -> Result<()> {
        Ok(())
    }

    /// Deletes everything the plugin created, for `maitred uninstall --purge`.
    fn purge(&self) -> Result<()> {
        Ok(())
    }
}

/// The `main` of a plugin program: reads the action and the request, calls the plugin and
/// prints its answer. `name` prefixes error messages in maitred's log.
pub fn run(name: &str, plugin: impl Plugin) -> ExitCode {
    let action = std::env::args().nth(1).unwrap_or_default();
    match dispatch(&plugin, &action) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{name}: {error:#}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(plugin: &impl Plugin, action: &str) -> Result<()> {
    match action {
        action::ACQUIRE => {
            let instance = plugin.acquire(&acquire_request()?)?;
            println!("{}", serde_json::to_string(&instance)?);
            Ok(())
        }
        action::RELEASE => match variable(env::HANDLE) {
            Some(handle) => plugin.release(&handle),
            None => Ok(()),
        },
        action::RECONCILE => plugin.reconcile(&handles()),
        action::PURGE => plugin.purge(),
        _ => bail!("unknown action {action:?}; expected acquire, release, reconcile or purge"),
    }
}

fn acquire_request() -> Result<Acquire> {
    let slot = variable(env::SLOT).with_context(|| format!("{} is not set", env::SLOT))?;
    Ok(Acquire {
        lock: variable(env::LOCK).unwrap_or_default(),
        slot: slot
            .parse()
            .with_context(|| format!("{} is {slot:?}", env::SLOT))?,
        task: variable(env::TASK).unwrap_or_default(),
    })
}

fn handles() -> Vec<String> {
    let all = variable(env::HANDLES).unwrap_or_default();
    all.lines().map(str::to_string).collect()
}

/// A variable's value; unset and empty are the same.
fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_json_round_trips_and_tolerates_missing_fields() {
        let instance = Instance::with_handle("sim-1");
        let json = serde_json::to_string(&instance).unwrap();
        assert_eq!(serde_json::from_str::<Instance>(&json).unwrap(), instance);
        let bare: Instance = serde_json::from_str("{}").unwrap();
        assert_eq!(bare, Instance::default());
    }
}
