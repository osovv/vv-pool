//! A pointer to the most recently scheduled attempt, never a list of successes.
//! Only admission advances this pointer: an older process can finish last.
use crate::{
    journal,
    model::{Outcome, Run, now},
    store::{read, save, valid_id},
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    path::Path,
};

#[derive(Default, Serialize, Deserialize)]
pub struct Policy {
    pub ttl_ms: Option<u64>,
    pub force: bool,
    pub candidate: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct Latest {
    pub id: String,
    ttl_ms: Option<u64>,
}

impl Latest {
    pub fn load(root: &Path, key: &str) -> Option<Self> {
        let latest: Self = read(&root.join("latest").join(key)).ok()?;
        valid_id(&latest.id).then_some(latest)
    }

    pub fn replace(root: &Path, run: &Run, ttl_ms: Option<u64>) -> Result<()> {
        let Some(key) = &run.key else { return Ok(()) };
        let index = root.join("latest");
        fs::create_dir_all(&index)?;
        save(
            &index.join(key),
            &Self {
                id: run.id.clone(),
                ttl_ms,
            },
        )
    }

    fn eligible(&self, root: &Path, key: &str, ttl_ms: u64, retention: u64) -> Option<u64> {
        let ttl = ttl_ms.min(self.ttl_ms?).min(retention);
        let dir = root.join("runs").join(&self.id);
        let run: Run = read(&dir.join("run.json")).ok()?;
        let result: Outcome = read(&dir.join("result.json")).ok()?;
        (run.id == self.id
            && run.key.as_deref() == Some(key)
            && run.started_ms? <= result.ended_ms
            && result.status == "succeeded"
            && result.code == 0
            && !dir.join("quarantine").exists()
            && !dir.join("cancel").exists()
            && fresh(now(), result.ended_ms, ttl))
        .then_some(result.bytes)
    }

    pub fn matches(&self, root: &Path, key: &str, policy: &Policy, retention: u64) -> bool {
        policy.candidate.as_ref() == Some(&self.id)
            && policy
                .ttl_ms
                .is_some_and(|ttl| self.eligible(root, key, ttl, retention).is_some())
    }
}

fn fresh(at: u64, end: u64, ttl: u64) -> bool {
    at.checked_sub(end).is_some_and(|age| age < ttl)
}

impl Policy {
    // Validate potentially large journals outside the serialized queue. Hold
    // the reader lock until admission rechecks the generation and pins the run.
    pub fn prepare(&mut self, root: &Path, key: &str) -> Option<File> {
        let latest = Latest::load(root, key)?;
        let bytes = latest.eligible(root, key, self.ttl_ms?, u64::MAX)?;
        let file = journal::validated(&root.join("runs").join(&latest.id), bytes).ok()?;
        self.candidate = Some(latest.id);
        Some(file)
    }
}

pub fn ttl(text: &str) -> Result<u64> {
    let (number, unit) = text
        .split_at_checked(text.len().saturating_sub(1))
        .unwrap_or_default();
    ensure!(
        number.bytes().all(|b| b.is_ascii_digit()),
        "expected a positive duration such as 30m"
    );
    let scale = match unit {
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => anyhow::bail!("expected s, m, h or d (for example 30m)"),
    };
    number
        .parse::<u64>()?
        .checked_mul(scale)
        .filter(|n| *n > 0)
        .ok_or_else(|| anyhow::anyhow!("duration must be positive and fit in milliseconds"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn age_is_bounded_and_clock_rollback_is_a_miss() {
        assert!(fresh(100, 100, 10));
        assert!(fresh(109, 100, 10));
        assert!(!fresh(110, 100, 10));
        assert!(!fresh(99, 100, 10));
    }
}
