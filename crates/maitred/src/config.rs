//! The config file: lock types, their limits and costs, groups, and the hook's rules.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::paths;
use crate::system::Pressure;

mod parse;

use parse::{Limits, LockExtras, parse, resolve};

/// Written by `maitred install`, and used as is when there is no config file.
pub const DEFAULT_CONFIG: &str = include_str!("../../../config.example.toml");

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroupTable {
    pub capacity: u32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookRule {
    /// A regex matched against the agent's shell command.
    pub pattern: String,
    pub lock: String,
    #[serde(default)]
    pub mode: HookMode,
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookMode {
    /// Refuse the command unless the agent holds this lock.
    #[default]
    Require,
    /// Only mark the agent's lock as used, so it does not count as idle.
    Touch,
}

/// A lock's plugin program.
#[derive(Clone, Debug, PartialEq)]
pub enum PluginRef {
    /// A `plugin` value with a `/` or a leading `~`.
    Path(PathBuf),
    /// A bare program name, looked up next to maitred's own executable and then on PATH.
    Command(String),
}

/// A lock type with every setting decided.
#[derive(Clone, Debug)]
pub struct Lock {
    pub capacity: u32,
    pub block_at: Pressure,
    pub min_free_memory_bytes: u64,
    /// New work waits while more of the CPU than this, in percent, would be busy.
    pub max_cpu_percent: f64,
    /// What one running instance is expected to take.
    pub memory_bytes: u64,
    pub cpu_cores: f64,
    pub warmup_seconds: u64,
    /// At most this many instances may be in their warmup at once, such as one simulator
    /// booting at a time.
    pub starts_at_once: Option<u32>,
    pub priority: i32,
    pub idle_release_minutes: Option<u64>,
    pub group: Option<String>,
    pub plugin: Option<PluginRef>,
    pub env: BTreeMap<String, String>,
    pub shims: Vec<String>,
    pub reconcile: bool,
    /// A released instance stays running for a request already waiting on this lock type.
    pub hand_over: bool,
}

#[derive(Debug)]
pub struct Config {
    pub owner_names: Vec<String>,
    allow_unlisted: bool,
    defaults: Limits,
    pub locks: BTreeMap<String, Lock>,
    pub groups: BTreeMap<String, GroupTable>,
    pub hook: Vec<HookRule>,
}

impl Config {
    pub fn load() -> Result<Config> {
        let path = paths::config_path();
        if !path.exists() {
            return parse(DEFAULT_CONFIG, Path::new("/"));
        }
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("/"));
        parse(&text, base).with_context(|| format!("in {}", path.display()))
    }

    /// The lock type `name`: its table, or `[defaults]` alone for a type the file doesn't list.
    pub fn lock(&self, name: &str) -> Option<Lock> {
        if let Some(lock) = self.locks.get(name) {
            return Some(lock.clone());
        }
        if !self.allow_unlisted {
            return None;
        }
        Some(resolve(
            &self.defaults,
            &Limits::default(),
            LockExtras::default(),
        ))
    }

    pub fn lock_for_shim(&self, command: &str) -> Option<&str> {
        let mut locks = self.locks.iter();
        let found = locks.find(|(_, lock)| lock.shims.iter().any(|shim| shim == command));
        found.map(|(name, _)| name.as_str())
    }

    pub fn all_shims(&self) -> Vec<String> {
        self.locks
            .values()
            .flat_map(|lock| lock.shims.iter().cloned())
            .collect()
    }
}

#[cfg(test)]
mod tests;
