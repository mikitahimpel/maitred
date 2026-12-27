//! `maitred install` and `maitred uninstall`: everything maitred puts on a Mac, put there and
//! taken away by one command each.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

use crate::builtin;
use crate::claude_settings;
use crate::client;
use crate::config::{Config, DEFAULT_CONFIG};
use crate::paths;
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
    remove_launch_agent()?;
    client::stop_daemon()?;
    shim::remove_all(&paths::bin_dir())?;
    claude_settings::remove_hook(&paths::claude_settings_path())?;
    if purge {
        purge_data();
    }
    remove_own_binary()?;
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

/// Deletes the config, the daemon's files and the simulator pool.
fn purge_data() {
    if let Err(error) = builtin::ios_sim::purge() {
        println!("left the simulator pool: {error:#}");
    }
    let config_dir = paths::config_path().parent().map(Path::to_path_buf);
    for dir in config_dir.into_iter().chain([paths::state_dir()]) {
        if dir.exists() && fs::remove_dir_all(&dir).is_ok() {
            println!("deleted {}", dir.display());
        }
    }
}

/// Removes the binary when install.sh put it in ~/.local/bin; a package manager's copy stays.
fn remove_own_binary() -> Result<()> {
    let exe = env::current_exe()?.canonicalize()?;
    let installed = paths::bin_dir().join("maitred");
    let installed = installed.canonicalize().unwrap_or(installed);
    if exe == installed {
        fs::remove_file(&exe)?;
        println!("removed {}", exe.display());
    } else {
        println!("left {}: remove it the way it was installed", exe.display());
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
