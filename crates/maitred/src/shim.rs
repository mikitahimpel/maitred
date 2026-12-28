//! Shims: maitred linked under a command's name (`~/.local/bin/xcodebuild`) runs the real
//! command under a lock, so every caller waits its turn without knowing about maitred.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};

use crate::client;
use crate::config::Config;
use crate::slot;

pub fn run(command: &str) -> Result<ExitCode> {
    let real = find_real_command(command)?;
    let args: Vec<OsString> = env::args_os().skip(1).collect();
    let config = match Config::load() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("maitred: running {command} without a lock: {error:#}");
            return Err(slot::exec(&real, &args)).context("running the command");
        }
    };
    let Some(lock) = config.lock_for_shim(command) else {
        return Err(slot::exec(&real, &args)).context("running the command");
    };
    slot::run(lock, client::task_label(None), &real, &args)
}

/// The first `command` on PATH that is not this binary.
fn find_real_command(command: &str) -> Result<PathBuf> {
    let me = env::current_exe()?.canonicalize()?;
    let path = env::var_os("PATH").unwrap_or_default();
    for dir in env::split_paths(&path) {
        let candidate = dir.join(command);
        let Ok(resolved) = candidate.canonicalize() else {
            continue;
        };
        if resolved != me && is_executable(&resolved) {
            return Ok(candidate);
        }
    }
    bail!("no {command} on PATH besides maitred's shim")
}

fn is_executable(path: &Path) -> bool {
    const ANY_EXECUTE_BIT: u32 = 0o111;
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && metadata.permissions().mode() & ANY_EXECUTE_BIT != 0
}

/// Links every configured shim to this binary in `dir`, leaving foreign files alone.
pub fn install(config: &Config, dir: &Path) -> Result<()> {
    let me = env::current_exe()?.canonicalize()?;
    fs::create_dir_all(dir)?;
    for command in config.all_shims() {
        install_one(&me, &dir.join(command))?;
    }
    Ok(())
}

fn install_one(target: &Path, link: &Path) -> Result<()> {
    if let Ok(existing) = fs::read_link(link) {
        if existing == target {
            println!("{} already links to maitred", link.display());
            return Ok(());
        }
        fs::remove_file(link)?;
    } else if link.exists() {
        println!(
            "skipped {}: a file that is not a link is there",
            link.display()
        );
        return Ok(());
    }
    symlink(target, link).with_context(|| format!("linking {}", link.display()))?;
    println!("linked {} to maitred", link.display());
    Ok(())
}

/// Removes every link in `dir` that leads to this binary, whatever command it stands for.
pub fn remove_all(dir: &Path) -> Result<()> {
    let me = env::current_exe()?.canonicalize()?;
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(());
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_link = fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink());
        let leads_here = path.canonicalize().is_ok_and(|target| target == me);
        if is_link && leads_here {
            fs::remove_file(&path)?;
            println!("removed {}", path.display());
        }
    }
    Ok(())
}
