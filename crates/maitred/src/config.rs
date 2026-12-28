//! The config file: lock types, their limits and costs, groups, and the hook's rules.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::paths;
use crate::system::Pressure;

/// Written by `maitred install`, and used as is when there is no config file.
pub const DEFAULT_CONFIG: &str = include_str!("../../../config.example.toml");

/// Values for a lock type that neither its table nor `[defaults]` sets.
const FALLBACK_CAPACITY: u32 = 2;
const FALLBACK_BLOCK_AT: Pressure = Pressure::Warn;
/// Room for the user's own apps next to agents' work.
const FALLBACK_MIN_FREE_MEMORY_GB: f64 = 2.0;
/// Above 1.5 runnable threads per core everything, the UI included, starts to lag.
const FALLBACK_MAX_LOAD_PER_CORE: f64 = 1.5;
const FALLBACK_MEMORY_GB: f64 = 1.0;
const FALLBACK_CPU_CORES: f64 = 1.0;
/// The 1-minute load average needs about this long to show a new build.
const FALLBACK_WARMUP_SECONDS: u64 = 90;

const BYTES_PER_GB: f64 = 1024.0 * 1024.0 * 1024.0;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfigFile {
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
struct Limits {
    capacity: Option<u32>,
    block_at: Option<Pressure>,
    min_free_memory_gb: Option<f64>,
    max_load_per_core: Option<f64>,
    memory_gb: Option<f64>,
    cpu_cores: Option<f64>,
    warmup_seconds: Option<u64>,
    priority: Option<i32>,
    idle_release_minutes: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LockTable {
    capacity: Option<u32>,
    block_at: Option<Pressure>,
    min_free_memory_gb: Option<f64>,
    max_load_per_core: Option<f64>,
    memory_gb: Option<f64>,
    cpu_cores: Option<f64>,
    warmup_seconds: Option<u64>,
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
    pub max_load_per_core: f64,
    /// What one running instance is expected to take.
    pub memory_bytes: u64,
    pub cpu_cores: f64,
    pub warmup_seconds: u64,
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

fn default_owner_names() -> Vec<String> {
    vec!["claude".to_string(), "codex".to_string()]
}

fn default_allow_unlisted() -> bool {
    true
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

/// The settings of a lock table that are not limits.
#[derive(Default)]
struct LockExtras {
    group: Option<String>,
    plugin: Option<PluginRef>,
    env: BTreeMap<String, String>,
    shims: Vec<String>,
    reconcile: bool,
    hand_over: bool,
}

fn parse(text: &str, base: &Path) -> Result<Config> {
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

fn split_table(table: LockTable, base: &Path) -> (Limits, LockExtras) {
    let limits = Limits {
        capacity: table.capacity,
        block_at: table.block_at,
        min_free_memory_gb: table.min_free_memory_gb,
        max_load_per_core: table.max_load_per_core,
        memory_gb: table.memory_gb,
        cpu_cores: table.cpu_cores,
        warmup_seconds: table.warmup_seconds,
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

fn resolve(defaults: &Limits, own: &Limits, extras: LockExtras) -> Lock {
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
        max_load_per_core: pick(
            own.max_load_per_core,
            defaults.max_load_per_core,
            FALLBACK_MAX_LOAD_PER_CORE,
        ),
        memory_bytes: gigabytes_to_bytes(memory_gb),
        cpu_cores: pick(own.cpu_cores, defaults.cpu_cores, FALLBACK_CPU_CORES),
        warmup_seconds: own
            .warmup_seconds
            .or(defaults.warmup_seconds)
            .unwrap_or(FALLBACK_WARMUP_SECONDS),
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

fn gigabytes_to_bytes(gigabytes: f64) -> u64 {
    (gigabytes.max(0.0) * BYTES_PER_GB) as u64
}

fn plugin_ref(value: &str, base: &Path) -> PluginRef {
    if value.contains('/') || value.starts_with('~') {
        return PluginRef::Path(expand_path(Path::new(value), base));
    }
    PluginRef::Command(value.to_string())
}

fn validate(config: &Config) -> Result<()> {
    for (name, lock) in &config.locks {
        if lock.capacity == 0 {
            bail!("lock {name}: capacity must be at least 1");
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

fn expand_path(path: &Path, base: &Path) -> PathBuf {
    if let Ok(rest) = path.strip_prefix("~") {
        return paths::home().join(rest);
    }
    if path.is_relative() {
        return base.join(path);
    }
    path.to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_parses() {
        let config = parse(DEFAULT_CONFIG, Path::new("/")).unwrap();
        assert!(config.locks.contains_key("xcodebuild"));
        assert!(config.locks.contains_key("ios-sim"));
    }

    #[test]
    fn lock_table_overrides_defaults_and_unlisted_uses_defaults() {
        let text = r#"
            [defaults]
            capacity = 5
            memory_gb = 2
            [locks.build]
            capacity = 1
        "#;
        let config = parse(text, Path::new("/")).unwrap();
        let build = config.lock("build").unwrap();
        assert_eq!(build.capacity, 1);
        assert_eq!(build.memory_bytes, gigabytes_to_bytes(2.0));
        let gradle = config.lock("gradle").unwrap();
        assert_eq!(gradle.capacity, 5);
        assert_eq!(gradle.block_at, FALLBACK_BLOCK_AT);
    }

    #[test]
    fn unlisted_locks_can_be_refused() {
        let config = parse("allow_unlisted = false", Path::new("/")).unwrap();
        assert!(config.lock("gradle").is_none());
    }

    #[test]
    fn plugin_is_a_program_name_or_a_path() {
        let base = Path::new("/etc/maitred");
        let command = PluginRef::Command("maitred-ios-sim".into());
        assert_eq!(plugin_ref("maitred-ios-sim", base), command);
        let relative = PluginRef::Path("/etc/maitred/plugins/gradle".into());
        assert_eq!(plugin_ref("./plugins/gradle", base), relative);
        assert!(parse("[locks.a]\nplugin = \"builtin:ios-sim\"", base).is_err());
    }

    #[test]
    fn unknown_keys_and_missing_groups_are_errors() {
        assert!(parse("[locks.a]\ncapasity = 1", Path::new("/")).is_err());
        assert!(parse("[locks.a]\ngroup = \"heavy\"", Path::new("/")).is_err());
        assert!(parse("[locks.a]\nhand_over = true", Path::new("/")).is_err());
    }
}
