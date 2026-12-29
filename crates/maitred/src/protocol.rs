//! Messages between the CLI and the daemon: one JSON object per line over a Unix socket.
//!
//! A request is one line. The daemon answers with one line, except for `Acquire`, which may
//! first send any number of `Waiting` lines. A lock acquired with `hold: false` lives as long
//! as the connection does.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    Acquire(AcquireRequest),
    Release {
        lock: String,
        owner_pid: i32,
    },
    /// Answers whether the owner holds the lock, and marks it as used.
    Touch {
        lock: String,
        owner_pid: i32,
    },
    Status,
    Pause {
        target: String,
    },
    Resume {
        target: String,
    },
    Stop,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcquireRequest {
    pub lock: String,
    pub task: String,
    pub owner_pid: i32,
    /// Keep the lock after the connection closes, until released or the owner exits.
    pub hold: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Response {
    Waiting { reason: String },
    Granted { grant: Grant },
    Released { released: bool },
    Touched { holds: bool },
    Status { status: Status },
    Signalled { processes: usize },
    Stopping,
    Error { message: String },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Grant {
    pub lease_id: u64,
    pub slot: u32,
    pub handle: Option<String>,
    /// Set in the environment of the command that runs under the lock.
    pub env: BTreeMap<String, String>,
    /// What the plugin wants the agent to read, such as which simulator to use.
    pub message: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Status {
    pub pressure: Option<String>,
    pub available_memory_gb: Option<f64>,
    #[serde(default)]
    pub cpu_busy_percent: Option<f64>,
    /// Memory and cores held back for work that started too recently to show in the load.
    pub reserved_memory_gb: f64,
    pub reserved_cores: f64,
    pub locks: Vec<LockStatus>,
    pub groups: Vec<GroupStatus>,
    pub leases: Vec<LeaseStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LockStatus {
    pub name: String,
    pub capacity: u32,
    pub in_use: u32,
    pub waiting: Vec<WaiterStatus>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct WaiterStatus {
    pub task: String,
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct GroupStatus {
    pub name: String,
    pub capacity: u32,
    pub in_use: u32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct LeaseStatus {
    pub id: u64,
    pub lock: String,
    pub task: String,
    pub owner_pid: i32,
    pub slot: u32,
    pub handle: Option<String>,
    pub hold: bool,
    pub paused: bool,
    pub starting: bool,
    pub idle_seconds: u64,
}
