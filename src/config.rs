//! The config file: which resources exist, how many of each may run, and the hook's rules.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::paths;
use crate::system::Pressure;

/// Used when there is no config file: builds are the one resource that needs no plugin.
const BUILTIN_CONFIG: &str = r#"
[resources.xcodebuild]
capacity = 2
shims = ["xcodebuild"]
"#;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub admission: Admission,
    /// Process names that own a held lease: it ends when that process exits.
    #[serde(default = "default_owner_names")]
    pub owner_names: Vec<String>,
    #[serde(default)]
    pub resources: BTreeMap<String, Resource>,
    #[serde(default)]
    pub hook: Vec<HookRule>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Admission {
    /// No new slot is handed out while memory pressure is at this level or above.
    #[serde(default = "default_block_at")]
    pub block_at: Pressure,
    /// No new slot is handed out while less memory than this is available.
    pub min_free_percent: Option<u32>,
}

impl Default for Admission {
    fn default() -> Self {
        Admission {
            block_at: default_block_at(),
            min_free_percent: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Resource {
    pub capacity: u32,
    /// An executable called as `<plugin> acquire|release|reconcile`; see the README.
    pub plugin: Option<PathBuf>,
    /// Passed to the plugin's environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Commands that, linked to maitred, run only inside a slot of this resource.
    #[serde(default)]
    pub shims: Vec<String>,
    /// A held lease not used for this long is released.
    pub idle_release_minutes: Option<u64>,
    /// Ask the plugin to stop instances that maitred did not hand out.
    #[serde(default)]
    pub reconcile: bool,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookRule {
    /// A regex matched against the agent's shell command.
    pub pattern: String,
    pub resource: String,
    #[serde(default)]
    pub mode: HookMode,
    pub message: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookMode {
    /// Refuse the command unless the agent holds a lease of the resource.
    #[default]
    Require,
    /// Only mark the agent's lease as used, so it does not count as idle.
    Touch,
}

fn default_owner_names() -> Vec<String> {
    vec!["claude".to_string(), "codex".to_string()]
}

fn default_block_at() -> Pressure {
    Pressure::Warn
}

impl Config {
    pub fn load() -> Result<Config> {
        let path = paths::config_path();
        if !path.exists() {
            return parse(BUILTIN_CONFIG, Path::new("/"));
        }
        let text =
            fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let base = path.parent().unwrap_or(Path::new("/"));
        parse(&text, base).with_context(|| format!("in {}", path.display()))
    }

    pub fn resource_for_shim(&self, command: &str) -> Option<&str> {
        let mut resources = self.resources.iter();
        let found = resources.find(|(_, resource)| resource.shims.iter().any(|s| s == command));
        found.map(|(name, _)| name.as_str())
    }
}

fn parse(text: &str, base: &Path) -> Result<Config> {
    let mut config: Config = toml::from_str(text)?;
    for resource in config.resources.values_mut() {
        if let Some(plugin) = &resource.plugin {
            resource.plugin = Some(expand_path(plugin, base));
        }
    }
    validate(&config)?;
    Ok(config)
}

fn validate(config: &Config) -> Result<()> {
    for (name, resource) in &config.resources {
        if resource.capacity == 0 {
            bail!("resource {name}: capacity must be at least 1");
        }
        if resource.reconcile && resource.plugin.is_none() {
            bail!("resource {name}: reconcile needs a plugin");
        }
    }
    for rule in &config.hook {
        if !config.resources.contains_key(&rule.resource) {
            bail!(
                "hook rule {:?}: no resource named {}",
                rule.pattern,
                rule.resource
            );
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
