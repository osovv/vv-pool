use serde::{Deserialize, Serialize};
use std::{ffi::OsString, path::PathBuf};

#[derive(Clone, Serialize, Deserialize)]
pub struct Spec {
    pub mask: u32,
    pub argv: Vec<OsString>,
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    pub salt: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub command: String,
    pub key: Option<String>,
    pub created_ms: u64,
    pub started_ms: Option<u64>,
    pub requests: u64,
    pub slot: Option<usize>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Outcome {
    pub status: String,
    pub code: i32,
    pub ended_ms: u64,
    pub bytes: u64,
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
