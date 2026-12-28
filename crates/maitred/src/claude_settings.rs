//! Adding and removing maitred's PreToolUse hook in Claude Code's settings.json, leaving
//! every other setting as it was.

use std::fs;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::{Map, Value, json};

/// Finds maitred's hook among others when removing it.
const HOOK_MARKER: &str = "maitred hook";
/// Does nothing once maitred is gone, so a leftover hook never breaks an agent's commands.
const HOOK_COMMAND: &str =
    "/bin/sh -c 'command -v maitred >/dev/null || exit 0; exec maitred hook'";
const HOOK_TIMEOUT_SECONDS: u64 = 10;

pub fn add_hook(path: &Path) -> Result<()> {
    let mut settings = read(path)?;
    if has_hook(&settings) {
        println!("Claude Code already has maitred's hook");
        return Ok(());
    }
    let entry = json!({
        "matcher": "Bash",
        "hooks": [{ "type": "command", "command": HOOK_COMMAND, "timeout": HOOK_TIMEOUT_SECONDS }],
    });
    let pre_tool_use = pre_tool_use(&mut settings)?;
    pre_tool_use.push(entry);
    write(path, &settings)?;
    println!("added maitred's hook to {}", path.display());
    Ok(())
}

pub fn remove_hook(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let mut settings = read(path)?;
    if !has_hook(&settings) {
        return Ok(());
    }
    let entries = pre_tool_use(&mut settings)?;
    for entry in entries.iter_mut() {
        if let Some(hooks) = entry.get_mut("hooks").and_then(Value::as_array_mut) {
            hooks.retain(|hook| !is_ours(hook));
        }
    }
    entries.retain(|entry| {
        entry["hooks"]
            .as_array()
            .is_some_and(|hooks| !hooks.is_empty())
    });
    let now_empty = entries.is_empty();
    let hooks = settings["hooks"]
        .as_object_mut()
        .context("hooks is not an object")?;
    if now_empty {
        hooks.remove("PreToolUse");
    }
    if hooks.is_empty() {
        settings.as_object_mut().map(|root| root.remove("hooks"));
    }
    write(path, &settings)?;
    println!("removed maitred's hook from {}", path.display());
    Ok(())
}

fn read(path: &Path) -> Result<Value> {
    if !path.exists() {
        return Ok(Value::Object(Map::new()));
    }
    let text = fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("{} is not valid JSON", path.display()))
}

/// Writes through a symbolic link to its target, so a settings file kept in a repo stays there.
fn write(path: &Path, settings: &Value) -> Result<()> {
    let target = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut text = serde_json::to_string_pretty(settings)?;
    text.push('\n');
    let staging = target.with_extension("json.maitred-tmp");
    fs::write(&staging, text)?;
    fs::rename(&staging, &target)?;
    Ok(())
}

fn pre_tool_use(settings: &mut Value) -> Result<&mut Vec<Value>> {
    let root = settings
        .as_object_mut()
        .context("settings.json is not an object")?;
    let hooks = root.entry("hooks").or_insert_with(|| json!({}));
    let hooks = hooks.as_object_mut().context("hooks is not an object")?;
    let entries = hooks.entry("PreToolUse").or_insert_with(|| json!([]));
    entries
        .as_array_mut()
        .context("hooks.PreToolUse is not a list")
}

fn has_hook(settings: &Value) -> bool {
    let entries = settings["hooks"]["PreToolUse"].as_array();
    let mut hooks = entries
        .into_iter()
        .flatten()
        .filter_map(|e| e["hooks"].as_array())
        .flatten();
    hooks.any(is_ours)
}

fn is_ours(hook: &Value) -> bool {
    hook["command"]
        .as_str()
        .is_some_and(|command| command.contains(HOOK_MARKER))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn add_then_remove_leaves_other_settings_alone() {
        let dir = std::env::temp_dir().join(format!("maitred-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let original = r#"{
  "theme": "auto",
  "hooks": {
    "SessionStart": [{ "hooks": [{ "type": "command", "command": "rex" }] }]
  }
}
"#;
        fs::write(&path, original).unwrap();
        add_hook(&path).unwrap();
        add_hook(&path).unwrap();
        let added = read(&path).unwrap();
        assert_eq!(added["hooks"]["PreToolUse"].as_array().unwrap().len(), 1);
        remove_hook(&path).unwrap();
        let removed = read(&path).unwrap();
        assert_eq!(removed, serde_json::from_str::<Value>(original).unwrap());
        let keys: Vec<&String> = removed.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["theme", "hooks"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
