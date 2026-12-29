//! Where maitred keeps its socket, lock, log and config.

use std::env;
use std::path::PathBuf;

pub fn home() -> PathBuf {
    env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

/// `MAITRED_STATE_DIR` lets tests run a daemon of their own next to the real one.
pub fn state_dir() -> PathBuf {
    match env::var_os("MAITRED_STATE_DIR") {
        Some(dir) => PathBuf::from(dir),
        None => home().join("Library/Application Support/maitred"),
    }
}

pub fn socket_path() -> PathBuf {
    state_dir().join("maitred.sock")
}

pub fn lock_path() -> PathBuf {
    state_dir().join("maitred.lock")
}

/// The locks held, so a restarted daemon knows which places are taken.
pub fn leases_path() -> PathBuf {
    state_dir().join("leases.json")
}

pub fn log_path() -> PathBuf {
    state_dir().join("maitred.log")
}

/// Where install.sh puts the binary and `maitred install` puts the shims.
pub fn bin_dir() -> PathBuf {
    home().join(".local/bin")
}

pub fn claude_settings_path() -> PathBuf {
    home().join(".claude/settings.json")
}

pub fn config_path() -> PathBuf {
    match env::var_os("MAITRED_CONFIG") {
        Some(path) => PathBuf::from(path),
        None => home().join(".config/maitred/config.toml"),
    }
}
