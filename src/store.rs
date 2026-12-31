use crate::model::{Outcome, now};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    env,
    fs::{self, File},
    io::{Read, Write},
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub fn id() -> Result<String> {
    let mut bytes = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:016x}", u64::from_be_bytes(bytes)))
}

pub fn valid_id(s: &str) -> bool {
    s.len() == 16 && s.bytes().all(|c| c.is_ascii_hexdigit())
}

pub fn home() -> Result<PathBuf> {
    let root = match env::var_os("VV_POOL_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(env::var_os("HOME").context("HOME is unset")?).join(".vv-pool"),
    };
    ensure!(root.is_absolute(), "pool home must be absolute");
    fs::create_dir_all(&root)?;
    let meta = fs::symlink_metadata(&root)?;
    // SAFETY: geteuid has no preconditions.
    ensure!(
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "pool home must be a private directory owned by you (chmod 700)"
    );
    for sub in ["runs", "requests"] {
        fs::create_dir_all(root.join(sub))?;
    }
    Ok(root)
}

pub fn read<T: DeserializeOwned>(path: &Path) -> Result<T> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

pub fn save(path: &Path, value: &impl Serialize) -> Result<()> {
    let tmp = path.with_extension(id()?);
    let mut file = File::create_new(&tmp)?;
    file.write_all(&serde_json::to_vec(value)?)?;
    file.sync_all()?;
    fs::rename(tmp, path)?;
    Ok(())
}

pub fn lock(path: &Path) -> Result<Option<File>> {
    let f = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn owner_alive(root: &Path, request: &str) -> bool {
    let path = root.join("requests").join(request);
    path.exists() && matches!(lock(&path), Ok(None))
}

pub fn failed(dir: &Path, status: &str) -> Result<()> {
    save(
        &dir.join("result.json"),
        &Outcome {
            status: status.to_string(),
            code: 125,
            ended_ms: now(),
            bytes: 0,
        },
    )
}

pub fn internal(root: &Path, name: &str) -> Result<Command> {
    let mut cmd = Command::new(env::current_exe()?);
    cmd.arg(name)
        .env_clear()
        .env("VV_POOL_HOME", root)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid is async-signal-safe; no allocation after fork.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    Ok(cmd)
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    pool: Pool,
    logs: Logs,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Pool {
    concurrency: Option<usize>,
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Logs {
    retention: Option<String>,
    max_size: Option<String>,
    max_run_size: Option<String>,
}

pub struct Limits {
    pub concurrency: usize,
    pub retention: u64,
    pub total: u64,
    pub per_run: u64,
}

pub fn limits(root: &Path) -> Result<Limits> {
    fn amount(text: &str, units: &[(&str, u64)]) -> Result<u64> {
        for &(suffix, mult) in units {
            if let Some(n) = text.strip_suffix(suffix) {
                return n
                    .parse::<u64>()?
                    .checked_mul(mult)
                    .filter(|v| *v > 0)
                    .context("invalid limit");
            }
        }
        anyhow::bail!("invalid unit in {text}")
    }
    let path = root.join("config.toml");
    let cfg: Config = match fs::read_to_string(path) {
        Ok(text) => toml::from_str(&text)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(e) => return Err(e.into()),
    };
    let concurrency = cfg.pool.concurrency.unwrap_or(2);
    ensure!(
        (1..=1024).contains(&concurrency),
        "concurrency must be 1..1024"
    );
    let sizes = [
        ("GiB", 1 << 30),
        ("MiB", 1 << 20),
        ("KiB", 1 << 10),
        ("B", 1),
    ];
    Ok(Limits {
        concurrency,
        retention: amount(
            cfg.logs.retention.as_deref().unwrap_or("7d"),
            &[("d", 86_400_000), ("h", 3_600_000), ("m", 60_000)],
        )?,
        total: amount(cfg.logs.max_size.as_deref().unwrap_or("2GiB"), &sizes)?,
        per_run: amount(cfg.logs.max_run_size.as_deref().unwrap_or("1GiB"), &sizes)?,
    })
}
