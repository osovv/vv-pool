mod cache;
mod coordinator;
mod help;
mod identity;
mod journal;
mod model;
mod report;
mod runner;
mod store;
mod supervisor;

use anyhow::{Context, Result, ensure};
use clap::{CommandFactory, Parser, Subcommand};
use coordinator::{Message, send};
use model::{Outcome, Receipt, Spec};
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
    about = "Limit concurrent local commands, share matching checks and keep their output.",
    override_usage = "vv-pool [OPTIONS] -- COMMAND [ARG]...\n       vv-pool <SUBCOMMAND> [OPTIONS]",
    disable_help_subcommand = true,
    after_help = "Use --help for examples, settings and exit codes, or help NAME for a command.",
    after_long_help = help::ROOT,
    arg_required_else_help = true,
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Share a live check across clean Git checkouts.
    ///
    /// Join an equivalent queued or running check in a clean Git checkout.
    #[arg(long)]
    dedupe: bool,
    /// Reuse a success, e.g. 30m (requires --dedupe).
    ///
    /// Use a positive integer followed by s, m, h or d.
    #[arg(long, requires="dedupe", value_name="TTL", value_parser=cache::ttl)]
    cache: Option<u64>,
    /// Skip cache reads but still join live work.
    ///
    /// Environment equivalent: VV_POOL_NO_CACHE=1.
    #[arg(long)]
    no_cache: bool,
    /// Ignore live and cached results; queue a new run.
    ///
    /// Environment equivalent: VV_POOL_FORCE=1.
    #[arg(long)]
    force: bool,
    /// Print the decision and run ID to stderr.
    ///
    /// Shows new, joined or cache-hit. Environment equivalent: VV_POOL_VERBOSE=1.
    #[arg(long)]
    verbose: bool,
    /// Add a key component (requires --dedupe).
    ///
    /// Use a version for an extra input. A salt cannot force a match.
    #[arg(long, requires = "dedupe", value_name = "SALT")]
    key: Option<String>,
    /// Write the run ID on admission.
    ///
    /// Use a file outside the checkout so it does not change Git status.
    #[arg(long, value_name = "PATH")]
    id_file: Option<PathBuf>,
    /// Program and arguments, passed without a shell.
    #[arg(last = true, value_name = "COMMAND")]
    argv: Vec<OsString>,
    #[command(subcommand)]
    action: Option<Action>,
}

#[derive(Subcommand)]
enum Action {
    /// Show pool locations without starting the coordinator or creating files.
    #[command(after_long_help=help::PATHS)]
    Paths {
        /// Write a version 1 JSON object with the mode and resolved paths.
        #[arg(long)]
        json: bool,
    },
    /// Show active and queued runs.
    #[command(after_long_help=help::STATUS)]
    Status {
        /// Write a version 1 JSON object with a runs array to stdout.
        #[arg(long)]
        json: bool,
    },
    /// List run history.
    #[command(after_long_help=help::RUNS)]
    Runs {
        /// Write a version 1 JSON object with a runs array to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Show aggregate execution and sharing statistics.
    #[command(after_long_help=help::STATS)]
    Stats {
        /// Write a version 1 JSON object with totals and timings to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Inspect a run by ID.
    #[command(after_long_help=help::INSPECT)]
    Inspect {
        /// Full 16-digit hexadecimal run ID from status, runs or --id-file.
        id: String,
        /// Write a version 1 JSON object for this run to stdout.
        #[arg(long)]
        json: bool,
    },
    /// Replay recorded output on the original streams.
    #[command(after_long_help=help::LOGS)]
    Logs {
        /// Full 16-digit hexadecimal run ID from status, runs or --id-file.
        id: String,
        /// Keep reading new output until the run finishes.
        #[arg(long, short)]
        follow: bool,
        /// Start with the last N lines. Use 0 with --follow for new output only.
        #[arg(long, short = 'n', value_name = "N")]
        tail: Option<usize>,
        /// Only replay the command's stdout, to stdout.
        #[arg(long, conflicts_with = "stderr")]
        stdout: bool,
        /// Only replay the command's stderr, to stderr.
        #[arg(long)]
        stderr: bool,
    },
    /// Wait for a run and return its exit code.
    #[command(after_long_help=help::WAIT)]
    Wait {
        /// Full 16-digit hexadecimal run ID from status, runs or --id-file.
        id: String,
    },
    /// Stop a queued or running command for all subscribers.
    #[command(after_long_help=help::CANCEL)]
    Cancel {
        /// Full 16-digit hexadecimal run ID from status, runs or --id-file.
        id: String,
    },
    /// Show full help for vv-pool or a named command.
    #[command(after_long_help=help::HELP)]
    Help {
        /// Subcommand name, for example logs. Omit for the overview.
        command: Option<String>,
    },
}

fn show_help(name: Option<&str>) -> Result<i32> {
    let mut cli = Cli::command();
    cli.build();
    match name {
        None => cli.print_long_help()?,
        Some(name) => match cli.find_subcommand_mut(name) {
            Some(cmd) => cmd.print_long_help()?,
            None => cli
                .error(
                    clap::error::ErrorKind::InvalidSubcommand,
                    format!("unknown command '{name}'; see vv-pool --help"),
                )
                .exit(),
        },
    }
    Ok(0)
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
                && !matches!(lock(&dir.join("slot")), Ok(None))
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

fn client(cli: Cli, mask: u32) -> Result<i32> {
    if let Some(action) = cli.action {
        match action {
            Action::Help { command } => return show_help(command.as_deref()),
            Action::Paths { json } => report::paths(json)?,
            Action::Status { json } => report::show(&home()?, "status", None, json)?,
            Action::Runs { json } => report::show(&home()?, "runs", None, json)?,
            Action::Stats { json } => report::show(&home()?, "stats", None, json)?,
            Action::Inspect { id, json } => {
                let root = &home()?;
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
                let root = &home()?;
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
                let root = &home()?;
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
                send(&home()?, &Message::Cancel(id))?;
            }
        }
        return Ok(0);
    }
    let root = &home()?;
    ensure!(!cli.argv.is_empty(), "expected -- COMMAND [ARGS]...");
    ensure!(
        env::var_os("VV_POOL_ACTIVE").is_none(),
        "nested execution: wrap leaf commands only"
    );
    let enabled = |name: &str| env::var_os(name).is_some_and(|v| v == "1");
    let force = cli.force || enabled("VV_POOL_FORCE");
    let bypass = force || cli.no_cache || enabled("VV_POOL_NO_CACHE");
    let verbose = cli.verbose || enabled("VV_POOL_VERBOSE");
    let spec = Spec {
        mask,
        argv: cli.argv,
        cwd: env::current_dir()?,
        env: env::vars_os()
            .filter(|(k, _)| {
                !matches!(
                    k.to_str(),
                    Some("VV_POOL_FORCE" | "VV_POOL_NO_CACHE" | "VV_POOL_VERBOSE")
                )
            })
            .collect(),
        salt: cli.key,
    };
    let key = if cli.dedupe {
        identity::key(&spec)
    } else {
        None
    };
    let mut policy = cache::Policy {
        ttl_ms: cli.cache,
        force,
        candidate: None,
    };
    let pin = if !bypass
        && let Some(key) = key.as_deref()
        && cli.cache.is_some()
    {
        policy.prepare(root, key)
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
        policy: Some(policy),
    };
    let receipt = match send(root, &msg) {
        Ok(id) => id,
        Err(e) => {
            let mapping = owner_path.with_extension("json");
            if !mapping.exists() {
                return Err(e);
            }
            read(&mapping)?
        }
    };
    drop(pin);
    let run_id = receipt.id();
    let dir = run_dir(root, run_id)?;
    if verbose {
        let decision = match receipt {
            Receipt::Plain(_) => "new",
            Receipt::Joined { .. } => "joined",
            Receipt::Cached { .. } => "cache-hit",
        };
        eprintln!("vv-pool: {decision} {run_id}");
    }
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
        let mut marker = dir.join("accepted").join(request);
        if matches!(receipt, Receipt::Cached { .. }) {
            marker.set_extension("cache");
        }
        File::create(marker)?;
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
    client(cli, mask)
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
