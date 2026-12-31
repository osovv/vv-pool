mod coordinator;
mod identity;
mod journal;
mod model;
mod report;
mod runner;
mod store;
mod supervisor;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use coordinator::{Message, send};
use model::{Outcome, Spec};
use signal_hook::{consts::signal::*, low_level};
use std::{
    env,
    ffi::OsString,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};
use store::*;

#[derive(Parser)]
#[command(
    version,
    about,
    arg_required_else_help = true,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Share a live check with equivalent clean Git checkouts.
    #[arg(long)]
    dedupe: bool,
    /// Additional identity salt (does not replace Git validation).
    #[arg(long, requires = "dedupe")]
    key: Option<String>,
    /// Write the assigned run ID to this file.
    #[arg(long)]
    id_file: Option<PathBuf>,
    #[arg(last = true, value_name = "COMMAND")]
    argv: Vec<OsString>,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Show active and queued runs.
    Status {
        #[arg(long)]
        json: bool,
    },
    /// List run history.
    Runs {
        #[arg(long)]
        json: bool,
    },
    /// Show aggregate execution and sharing statistics.
    Stats {
        #[arg(long)]
        json: bool,
    },
    /// Inspect a run by ID.
    Inspect {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Replay recorded output on the original streams.
    Logs {
        id: String,
        #[arg(long, short)]
        follow: bool,
        #[arg(long, short = 'n')]
        tail: Option<usize>,
        #[arg(long, conflicts_with = "stderr")]
        stdout: bool,
        #[arg(long)]
        stderr: bool,
    },
    /// Wait for a run and return its exit code.
    Wait { id: String },
    /// Stop a queued or running command for all subscribers.
    Cancel { id: String },
}

fn run_dir(root: &Path, id: &str) -> Result<PathBuf> {
    let dir = root.join("runs").join(id);
    ensure!(
        valid_id(id) && dir.join("run.json").exists(),
        "unknown run ID"
    );
    Ok(dir)
}

// Clients read the journal directly. If the coordinator dies while a reader
// waits, restart it for reconciliation, never resubmit the command.
fn watch(root: &Path, dir: &Path) -> Arc<AtomicBool> {
    let failed = Arc::new(AtomicBool::new(false));
    let stop = failed.clone();
    let (root, dir) = (root.to_owned(), dir.to_owned());
    thread::spawn(move || {
        while !dir.join("result.json").exists() {
            thread::sleep(Duration::from_millis(300));
            if !dir.join("result.json").exists()
                && !matches!(lock(&root.join("coordinator.lock")), Ok(None))
                && send(&root, &Message::Ping).is_err()
                // A live supervisor can finish without a coordinator. Keep
                // its client lease even when new admission is unavailable.
                && matches!(lock(&dir.join("slot")), Ok(Some(_)))
                && !dir.join("result.json").exists()
            {
                stop.store(true, Ordering::Relaxed);
                break;
            }
        }
    });
    failed
}

fn exit(outcome: Outcome) -> i32 {
    if !matches!(outcome.status.as_str(), "succeeded" | "failed") {
        eprintln!("vv-pool: {}", outcome.status);
    }
    outcome.code
}

fn client(root: &Path, cli: Cli, mask: u32) -> Result<i32> {
    if let Some(action) = cli.action {
        match action {
            Action::Status { json } => report::show(root, "status", None, json)?,
            Action::Runs { json } => report::show(root, "runs", None, json)?,
            Action::Stats { json } => report::show(root, "stats", None, json)?,
            Action::Inspect { id, json } => {
                run_dir(root, &id)?;
                report::show(root, "inspect", Some(&id), json)?;
            }
            Action::Logs {
                id,
                follow,
                tail,
                stdout,
                stderr,
            } => {
                let dir = run_dir(root, &id)?;
                let lost = if follow {
                    watch(root, &dir)
                } else {
                    Arc::default()
                };
                journal::replay(
                    &dir,
                    follow,
                    tail,
                    (stdout || stderr).then_some(stderr),
                    &lost,
                )?;
                ensure!(!lost.load(Ordering::Relaxed), "coordinator unavailable");
            }
            Action::Wait { id } => {
                let dir = run_dir(root, &id)?;
                let lost = watch(root, &dir);
                loop {
                    ensure!(!lost.load(Ordering::Relaxed), "coordinator unavailable");
                    if dir.join("result.json").exists() {
                        return Ok(exit(read(&dir.join("result.json"))?));
                    }
                    thread::sleep(Duration::from_millis(40));
                }
            }
            Action::Cancel { id } => {
                send(root, &Message::Cancel(id))?;
            }
        }
        return Ok(0);
    }
    ensure!(!cli.argv.is_empty(), "expected -- COMMAND [ARGS]...");
    ensure!(
        env::var_os("VV_POOL_ACTIVE").is_none(),
        "nested execution: wrap leaf commands only"
    );
    let spec = Spec {
        mask,
        argv: cli.argv,
        cwd: env::current_dir()?,
        env: env::vars_os().collect(),
        salt: cli.key,
    };
    let key = if cli.dedupe {
        identity::key(&spec)
    } else {
        None
    };
    let request = id()?;
    let owner_path = root.join("requests").join(&request);
    let _owner = lock(&owner_path)?.context("request ID collision")?;
    let msg = Message::Submit {
        request: request.clone(),
        spec,
        key,
    };
    let run_id = match send(root, &msg) {
        Ok(id) => id,
        Err(e) => {
            let mapping = owner_path.with_extension("json");
            if !mapping.exists() {
                return Err(e);
            }
            read(&mapping)?
        }
    };
    let dir = run_dir(root, &run_id)?;
    if let Some(path) = cli.id_file {
        fs::write(path, format!("{run_id}\n"))?;
    }
    let lost = watch(root, &dir);
    journal::replay(&dir, true, None, None, &lost)?;
    ensure!(!lost.load(Ordering::Relaxed), "coordinator unavailable");
    let result: Outcome = read(&dir.join("result.json"))?;
    if matches!(result.status.as_str(), "succeeded" | "failed") {
        if let Message::Submit {
            spec,
            key: Some(key),
            ..
        } = &msg
        {
            ensure!(
                identity::key(spec).as_ref() == Some(key),
                "stale: requesting checkout changed"
            );
        }
        File::create(dir.join("accepted").join(request))?;
    }
    Ok(exit(result))
}

fn run() -> Result<i32> {
    // SAFETY: set once before creating any threads. All state is user-private.
    let mask = unsafe { libc::umask(0o077) };
    // SAFETY: restore child wait semantics before spawning any threads.
    unsafe {
        libc::signal(SIGCHLD, libc::SIG_DFL);
    }
    #[cfg(target_os = "macos")]
    let mask = u32::from(mask);
    match env::args_os().nth(1).as_deref().and_then(|a| a.to_str()) {
        Some("__coordinate") => return coordinator::serve(&home()?).map(|_| 0),
        Some("__supervise") => {
            return runner::supervise(&home()?, &env::args().skip(2).collect::<Vec<_>>())
                .map(|_| 0);
        }
        _ => {}
    }
    let cli = Cli::parse();
    for sig in [SIGINT, SIGTERM, SIGHUP] {
        // SAFETY: _exit is async-signal-safe. Kernel descriptor cleanup drops
        // our lease immediately, including when a downstream pipe is full.
        unsafe {
            low_level::register(sig, move || low_level::exit(128 + sig))?;
        }
    }
    client(&home()?, cli, mask)
}

fn main() {
    let code = match run() {
        Ok(code) => code,
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe) =>
        {
            141
        }
        Err(err) => {
            eprintln!("vv-pool: {err:#}");
            125
        }
    };
    std::process::exit(code);
}
