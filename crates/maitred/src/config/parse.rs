//! Reading the config file: its tables, the defaults they fall back on, and the checks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::paths;
use crate::system::Pressure;

use super::{Config, GroupTable, HookRule, Lock, PluginRef};

/// Values for a lock type that neither its table nor `[defaults]` sets.
pub(super) const FALLBACK_CAPACITY: u32 = 2;
pub(super) const FALLBACK_BLOCK_AT: Pressure = Pressure::Warn;
/// Room for the user's own apps next to agents' work.
pub(super) const FALLBACK_MIN_FREE_MEMORY_GB: f64 = 2.0;
/// Leaves a few cores for the user's own apps and for agents' editors and dev servers.
pub(super) const FALLBACK_MAX_CPU_PERCENT: f64 = 85.0;
pub(super) const FALLBACK_MEMORY_GB: f64 = 1.0;
pub(super) const FALLBACK_CPU_CORES: f64 = 1.0;
/// A build or a booting simulator takes about this long to reach its full use of the CPU.
pub(super) const FALLBACK_WARMUP_SECONDS: u64 = 90;

pub(super) const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ConfigFile {
    #[serde(default)]
    defaults: Limits,
    #[serde(default = "default_owner_names")]
    owner_names: Vec<String>,
    #[serde(default = "default_allow_unlisted")]
    allow_unlisted: bool,
    #[serde(default)]
    locks: BTreeMap<String, LockTable>,
    #[serde(default)]
    groups: BTreeMap<String, GroupTable>,
    #[serde(default)]
    hook: Vec<HookRule>,
}

/// Settings a lock type may set; whatever it leaves out comes from `[defaults]`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Limits {
    capacity: Option<u32>,
    block_at: Option<Pressure>,
    min_free_memory_gb: Option<f64>,
    max_cpu_percent: Option<f64>,
    memory_gb: Option<f64>,
    cpu_cores: Option<f64>,
    warmup_seconds: Option<u64>,
    starts_at_once: Option<u32>,
    priority: Option<i32>,
    idle_release_minutes: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LockTable {
    capacity: Option<u32>,
    block_at: Option<Pressure>,
    min_free_memory_gb: Option<f64>,
    max_cpu_percent: Option<f64>,
    memory_gb: Option<f64>,
    cpu_cores: Option<f64>,
    warmup_seconds: Option<u64>,
    starts_at_once: Option<u32>,
    priority: Option<i32>,
    idle_release_minutes: Option<u64>,
    group: Option<String>,
    plugin: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    shims: Vec<String>,
    #[serde(default)]
    reconcile: bool,
    #[serde(default)]
    hand_over: bool,
}

pub(super) fn default_owner_names() -> Vec<String> {
    vec!["claude".to_string(), "codex".to_string()]
}

pub(super) fn default_allow_unlisted() -> bool {
    true
}

/// The settings of a lock table that are not limits.
#[derive(Default)]
pub(super) struct LockExtras {
    group: Option<String>,
    plugin: Option<PluginRef>,
    env: BTreeMap<String, String>,
    shims: Vec<String>,
    reconcile: bool,
    hand_over: bool,
}

pub(super) fn parse(text: &str, base: &Path) -> Result<Config> {
    let file: ConfigFile = toml::from_str(text)?;
    let mut locks = BTreeMap::new();
    for (name, table) in file.locks {
        let (limits, extras) = split_table(table, base);
        locks.insert(name, resolve(&file.defaults, &limits, extras));
    }
    let config = Config {
        owner_names: file.owner_names,
        allow_unlisted: file.allow_unlisted,
        defaults: file.defaults,
        locks,
        groups: file.groups,
        hook: file.hook,
    };
    validate(&config)?;
    Ok(config)
}

pub(super) fn split_table(table: LockTable, base: &Path) -> (Limits, LockExtras) {
    let limits = Limits {
        capacity: table.capacity,
        block_at: table.block_at,
        min_free_memory_gb: table.min_free_memory_gb,
        max_cpu_percent: table.max_cpu_percent,
        memory_gb: table.memory_gb,
        cpu_cores: table.cpu_cores,
        warmup_seconds: table.warmup_seconds,
        starts_at_once: table.starts_at_once,
        priority: table.priority,
        idle_release_minutes: table.idle_release_minutes,
    };
    let extras = LockExtras {
        group: table.group,
        plugin: table
            .plugin
            .as_deref()
            .map(|plugin| plugin_ref(plugin, base)),
        env: table.env,
        shims: table.shims,
        reconcile: table.reconcile,
        hand_over: table.hand_over,
    };
    (limits, extras)
}

pub(super) fn resolve(defaults: &Limits, own: &Limits, extras: LockExtras) -> Lock {
    let pick =
        |own: Option<f64>, default: Option<f64>, fallback: f64| own.or(default).unwrap_or(fallback);
    let min_free_gb = pick(
        own.min_free_memory_gb,
        defaults.min_free_memory_gb,
        FALLBACK_MIN_FREE_MEMORY_GB,
    );
    let memory_gb = pick(own.memory_gb, defaults.memory_gb, FALLBACK_MEMORY_GB);
    Lock {
        capacity: own
            .capacity
            .or(defaults.capacity)
            .unwrap_or(FALLBACK_CAPACITY),
        block_at: own
            .block_at
            .or(defaults.block_at)
            .unwrap_or(FALLBACK_BLOCK_AT),
        min_free_memory_bytes: gigabytes_to_bytes(min_free_gb),
        max_cpu_percent: pick(
            own.max_cpu_percent,
            defaults.max_cpu_percent,
            FALLBACK_MAX_CPU_PERCENT,
        ),
        memory_bytes: gigabytes_to_bytes(memory_gb),
        cpu_cores: pick(own.cpu_cores, defaults.cpu_cores, FALLBACK_CPU_CORES),
        warmup_seconds: own
            .warmup_seconds
            .or(defaults.warmup_seconds)
            .unwrap_or(FALLBACK_WARMUP_SECONDS),
        starts_at_once: own.starts_at_once.or(defaults.starts_at_once),
        priority: own.priority.or(defaults.priority).unwrap_or(0),
        idle_release_minutes: own.idle_release_minutes.or(defaults.idle_release_minutes),
        group: extras.group,
        plugin: extras.plugin,
        env: extras.env,
        shims: extras.shims,
        reconcile: extras.reconcile,
        hand_over: extras.hand_over,
    }
}

pub(super) fn gigabytes_to_bytes(gigabytes: f64) -> u64 {
    (gigabytes.max(0.0) * BYTES_PER_GB) as u64
}

pub(super) fn plugin_ref(value: &str, base: &Path) -> PluginRef {
    if value.contains('/') || value.starts_with('~') {
        return PluginRef::Path(expand_path(Path::new(value), base));
    }
    PluginRef::Command(value.to_string())
}

pub(super) fn validate(config: &Config) -> Result<()> {
    for (name, lock) in &config.locks {
        if lock.capacity == 0 {
            bail!("lock {name}: capacity must be at least 1");
        }
        if lock.starts_at_once == Some(0) {
            bail!("lock {name}: starts_at_once must be at least 1");
        }
        if lock.reconcile && lock.plugin.is_none() {
            bail!("lock {name}: reconcile needs a plugin");
        }
        if lock.hand_over && lock.plugin.is_none() {
            bail!("lock {name}: hand_over needs a plugin");
        }
        if let Some(group) = &lock.group
            && !config.groups.contains_key(group)
        {
            bail!("lock {name}: no [groups.{group}] table");
        }
        if let Some(PluginRef::Command(plugin)) = &lock.plugin
            && plugin.contains(':')
        {
            bail!("lock {name}: plugin {plugin:?} is not a program name or a path");
        }
    }
    for (name, group) in &config.groups {
        if group.capacity == 0 {
            bail!("group {name}: capacity must be at least 1");
        }
    }
    for rule in &config.hook {
        if config.lock(&rule.lock).is_none() {
            bail!("hook rule {:?}: no lock named {}", rule.pattern, rule.lock);
        }
        regex::Regex::new(&rule.pattern)
            .with_context(|| format!("hook rule pattern {:?}", rule.pattern))?;
    }
    Ok(())
}

pub(super) fn expand_path(path: &Path, base: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~") {
        return paths::home().join(rest);
    }
    if path.is_relative() {
        return base.join(path);
    }
    path.to_path_buf()
}
