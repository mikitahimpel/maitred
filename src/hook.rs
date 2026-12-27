//! The Claude Code PreToolUse hook: refuses a shell command that needs a resource the agent
//! has not acquired, and tells the agent how to acquire it.

use std::io::Read;
use std::process::ExitCode;

use anyhow::Result;
use regex::Regex;
use serde::Deserialize;
use serde_json::json;

use crate::client;
use crate::config::{Config, HookMode, HookRule};
use crate::protocol::{Request, Response};

#[derive(Deserialize)]
struct HookInput {
    tool_name: String,
    #[serde(default)]
    tool_input: serde_json::Value,
}

pub fn run(config: &Config) -> Result<ExitCode> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let Ok(input) = serde_json::from_str::<HookInput>(&input) else {
        return Ok(ExitCode::SUCCESS);
    };
    let command = input
        .tool_input
        .get("command")
        .and_then(|c| c.as_str())
        .unwrap_or("");
    if input.tool_name != "Bash" || command.contains("maitred") {
        return Ok(ExitCode::SUCCESS);
    }
    let owner_pid = client::resolve_owner(config);
    for rule in &config.hook {
        let Ok(pattern) = Regex::new(&rule.pattern) else {
            continue;
        };
        if !pattern.is_match(command) {
            continue;
        }
        let holds = touch(&rule.resource, owner_pid);
        if rule.mode == HookMode::Require && holds == Some(false) {
            print_denial(&denial_message(rule));
            return Ok(ExitCode::SUCCESS);
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// `None` when the daemon cannot answer: the command then runs, as if maitred were absent.
fn touch(resource: &str, owner_pid: i32) -> Option<bool> {
    let request = Request::Touch {
        resource: resource.into(),
        owner_pid,
    };
    match client::call(&request) {
        Ok(Response::Touched { holds }) => Some(holds),
        _ => None,
    }
}

fn denial_message(rule: &HookRule) -> String {
    if let Some(message) = &rule.message {
        return message.clone();
    }
    let resource = &rule.resource;
    format!(
        "This Mac caps how many {resource} run at once. First run `maitred acquire {resource}`: \
         it waits for a free one, starts it for this task and prints how to use it. Then run \
         this command again. Run `maitred release {resource}` when the task no longer needs it."
    )
}

fn print_denial(reason: &str) {
    let output = json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "deny",
            "permissionDecisionReason": reason,
        }
    });
    println!("{output}");
}
