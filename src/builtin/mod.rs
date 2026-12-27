//! Plugins compiled into maitred, run as `maitred builtin <name> <action>`.

pub mod ios_sim;

use anyhow::{Result, bail};

const NAMES: &[&str] = &["ios-sim"];

pub fn exists(name: &str) -> bool {
    NAMES.contains(&name)
}

pub fn run(name: &str, action: &str) -> Result<()> {
    match name {
        "ios-sim" => ios_sim::run(action),
        _ => bail!("no built-in plugin named {name}"),
    }
}
