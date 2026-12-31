use serde::{Deserialize, Serialize};
use std::{ffi::OsString, path::PathBuf};

#[derive(Clone, Serialize, Deserialize)]
pub struct Spec {
    pub mask: u32,
    pub argv: Vec<OsString>,
    #[serde(with = "cwd")]
    pub cwd: PathBuf,
    pub env: Vec<(OsString, OsString)>,
    pub salt: Option<String>,
}

// Keep ordinary paths readable on the local wire, but never lossily convert
// Unix directory names. PathBuf's default serializer only handles UTF-8.
mod cwd {
    use serde::{Deserialize, Deserializer, Serializer};
    use std::{
        ffi::OsString,
        os::unix::ffi::{OsStrExt, OsStringExt},
        path::{Path, PathBuf},
    };
    pub fn serialize<S: Serializer>(path: &Path, s: S) -> Result<S::Ok, S::Error> {
        match path.to_str() {
            Some(text) => s.serialize_str(text),
            None => s.serialize_bytes(path.as_os_str().as_bytes()),
        }
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Wire {
            Text(PathBuf),
            Bytes(Vec<u8>),
        }
        Ok(match Wire::deserialize(d)? {
            Wire::Text(path) => path,
            Wire::Bytes(bytes) => OsString::from_vec(bytes).into(),
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub command: String,
    pub key: Option<String>,
    pub created_ms: u64,
    pub started_ms: Option<u64>,
    // Legacy summaries stored a counter. New summaries use durable receipts.
    #[serde(default)]
    pub requests: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum Receipt {
    Plain(String),
    Joined { joined: String },
    Cached { cached: String },
}

impl Receipt {
    pub fn id(&self) -> &str {
        match self {
            Self::Plain(id) | Self::Joined { joined: id } | Self::Cached { cached: id } => id,
        }
    }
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
