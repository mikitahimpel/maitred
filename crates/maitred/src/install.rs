//! `maitred install` and `maitred uninstall`: everything maitred puts on a Mac, put there and
//! taken away by one command each.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use crate::claude_settings;
use crate::client;
use crate::config::{Config, DEFAULT_CONFIG, Lock};
use crate::paths;
use crate::plugin;
use crate::shim;

const LAUNCHD_LABEL: &str = "com.github.mikitahimpel.maitred";

pub struct Parts {
    pub launchd: bool,
    pub shims: bool,
    pub hook: bool,
}

pub fn install(parts: Parts) -> Result<()> {
    write_config_if_missing()?;
    let config = Config::load()?;
    let exe = env::current_exe()?.canonicalize()?;
    if parts.launchd {
        install_launch_agent(&exe)?;
    }
    if parts.shims {
        shim::install(&config, &paths::bin_dir())?;
        warn_if_shims_are_shadowed(&config);
    }
    if parts.hook {
        claude_settings::add_hook(&paths::claude_settings_path())?;
    }
    println!("maitred is installed. `maitred status` shows the locks.");
    Ok(())
}

pub fn uninstall(purge: bool) -> Result<()> {
    // Read before --purge deletes the config: it names the plugins to purge and remove.
    let plugin_locks = plugin_locks();
    remove_launch_agent()?;
    client::stop_daemon()?;
    shim::remove_all(&paths::bin_dir())?;
    claude_settings::remove_hook(&paths::claude_settings_path())?;
    if purge {
        purge_plugins(&plugin_locks);
        purge_files();
    }
    remove_installed_binaries(&plugin_locks)?;
    println!("maitred is uninstalled.");
    Ok(())
}

fn write_config_if_missing() -> Result<()> {
    let path = paths::config_path();
    if path.exists() {
        println!("kept the config at {}", path.display());
        return Ok(());
    }
    let dir = path.parent().context("the config path has no folder")?;
    fs::create_dir_all(dir)?;
    fs::write(&path, DEFAULT_CONFIG)?;
    println!("wrote the config to {}", path.display());
    Ok(())
}

fn launch_agent_path() -> PathBuf {
    paths::home().join(format!("Library/LaunchAgents/{LAUNCHD_LABEL}.plist"))
}

fn launchd_domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

/// Stops any daemon a command started on demand, so launchd's copy takes over its socket.
fn install_launch_agent(exe: &Path) -> Result<()> {
    client::stop_daemon()?;
    let path = launch_agent_path();
    fs::create_dir_all(path.parent().context("no LaunchAgents folder")?)?;
    fs::write(&path, launch_agent_plist(exe))?;
    let service = format!("{}/{LAUNCHD_LABEL}", launchd_domain());
    bootout(&service);
    launchctl(&["bootstrap", &launchd_domain(), &path.to_string_lossy()])?;
    println!("started the daemon as launchd agent {LAUNCHD_LABEL}");
    Ok(())
}

fn launch_agent_plist(exe: &Path) -> String {
    let exe = xml_escape(&exe.to_string_lossy());
    let log = xml_escape(&paths::log_path().to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>{LAUNCHD_LABEL}</string>
  <key>ProgramArguments</key><array><string>{exe}</string><string>daemon</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>StandardOutPath</key><string>{log}</string>
  <key>StandardErrorPath</key><string>{log}</string>
</dict>
</plist>
"#
    )
}

fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn remove_launch_agent() -> Result<()> {
    let path = launch_agent_path();
    let service = format!("{}/{LAUNCHD_LABEL}", launchd_domain());
    bootout(&service);
    if path.exists() {
        fs::remove_file(&path)?;
        println!("removed launchd agent {LAUNCHD_LABEL}");
    }
    Ok(())
}

/// Unloads the agent if it is loaded; launchctl's complaint when it isn't is not shown.
fn bootout(service: &str) {
    let _ = Command::new("launchctl")
        .args(["bootout", service])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

fn launchctl(args: &[&str]) -> Result<()> {
    let status = Command::new("launchctl")
        .args(args)
        .status()
        .context("running launchctl")?;
    anyhow::ensure!(
        status.success(),
        "launchctl {} failed: {status}",
        args.join(" ")
    );
    Ok(())
}

/// A shim only works when its folder comes before the real command's on PATH.
fn warn_if_shims_are_shadowed(config: &Config) {
    let bin_dir = paths::bin_dir();
    let path = env::var_os("PATH").unwrap_or_default();
    for command in config.all_shims() {
        let first = env::split_paths(&path).find(|dir| dir.join(&command).exists());
        if first.as_deref() != Some(bin_dir.as_path()) {
            println!(
                "warning: {} is not first on PATH for {command}; put it before /usr/bin",
                bin_dir.display()
            );
        }
    }
}

/// The configured lock types that have a plugin. A broken config has none to clean up.
fn plugin_locks() -> Vec<(String, Lock)> {
    let Ok(config) = Config::load() else {
        return Vec::new();
    };
    let locks = config.locks.into_iter();
    locks.filter(|(_, lock)| lock.plugin.is_some()).collect()
}

/// Lets each plugin delete what it created, such as the simulator pool.
fn purge_plugins(plugin_locks: &[(String, Lock)]) {
    for (name, lock) in plugin_locks {
        let Some(plugin_ref) = &lock.plugin else {
            continue;
        };
        let mut env = lock.env.clone();
        env.insert(maitred_plugin::env::LOCK.into(), name.clone());
        if let Err(error) = plugin::purge(plugin_ref, &env) {
            println!("left what lock {name}'s plugin created: {error:#}");
        }
    }
}

/// Deletes the config and the daemon's files.
fn purge_files() {
    let config_dir = paths::config_path().parent().map(Path::to_path_buf);
    for dir in config_dir.into_iter().chain([paths::state_dir()]) {
        if dir.exists() && fs::remove_dir_all(&dir).is_ok() {
            println!("deleted {}", dir.display());
        }
    }
}

/// Removes maitred and the plugin programs next to it when install.sh put them in
/// ~/.local/bin; a package manager's copies stay.
fn remove_installed_binaries(plugin_locks: &[(String, Lock)]) -> Result<()> {
    let exe = env::current_exe()?.canonicalize()?;
    let bin_dir = paths::bin_dir();
    let bin_dir = bin_dir.canonicalize().unwrap_or(bin_dir);
    if exe.parent() != Some(bin_dir.as_path()) {
        println!("left {}: remove it the way it was installed", exe.display());
        return Ok(());
    }
    let plugin_refs = plugin_locks
        .iter()
        .filter_map(|(_, lock)| lock.plugin.as_ref());
    let programs = plugin_refs.filter_map(|plugin_ref| plugin::program(plugin_ref).ok());
    let beside = programs.filter(|program| program.parent() == Some(bin_dir.as_path()));
    let mut binaries: Vec<PathBuf> = beside.chain([exe]).collect();
    binaries.dedup();
    for binary in binaries {
        fs::remove_file(&binary)?;
        println!("removed {}", binary.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_agent_plist_is_valid() {
        let path = env::temp_dir().join(format!("maitred-plist-{}.plist", std::process::id()));
        fs::write(&path, launch_agent_plist(Path::new("/opt/a & b/maitred"))).unwrap();
        let lint = Command::new("/usr/bin/plutil")
            .arg("-lint")
            .arg(&path)
            .output();
        fs::remove_file(&path).unwrap();
        // Nix builds in a sandbox without macOS's tools.
        let Ok(lint) = lint else {
            eprintln!("skipped: no /usr/bin/plutil here");
            return;
        };
        assert!(
            lint.status.success(),
            "{}",
            String::from_utf8_lossy(&lint.stdout)
        );
    }
}
