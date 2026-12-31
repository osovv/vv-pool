//! One process group, two polled pipes and one journal writer.
use crate::{
    journal::Writer,
    model::{Outcome, Spec, now},
};
use std::{
    fs::File,
    io::{self, ErrorKind, Read},
    os::unix::{
        io::AsRawFd,
        process::{CommandExt, ExitStatusExt},
    },
    path::Path,
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

const GRACE: Duration = Duration::from_secs(1);

trait Pipe: Read + AsRawFd {}
impl<T: Read + AsRawFd> Pipe for T {}

fn pump(
    streams: &mut [Option<&mut dyn Pipe>; 2],
    writer: &mut Writer,
    buf: &mut [u8],
) -> anyhow::Result<()> {
    let mut fds = streams.each_ref().map(|stream| libc::pollfd {
        fd: stream.as_ref().map_or(-1, |p| p.as_raw_fd()),
        events: libc::POLLIN,
        revents: 0,
    });
    // SAFETY: exactly two initialized descriptors, -1 disables a drained pipe.
    let ready = unsafe { libc::poll(fds.as_mut_ptr(), 2, 20) };
    if ready < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != ErrorKind::Interrupted {
            return Err(err.into());
        }
    }
    // One bounded read per ready pipe keeps cancellation and stderr responsive
    // even for an infinite stream of stdout. There are no competing readers.
    for (index, stream) in streams.iter_mut().enumerate() {
        if fds[index].revents == 0 {
            continue;
        }
        if let Some(pipe) = stream {
            match pipe.read(buf) {
                Ok(0) => *stream = None,
                Ok(n) => writer.append(index == 1, &buf[..n])?,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Ok(())
}

fn exited(pid: libc::pid_t) -> io::Result<bool> {
    // SAFETY: waitid fills siginfo for our own child. WNOWAIT keeps the
    // leader unreaped and its group identity pinned until the final signal.
    unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        if libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(info.si_pid() == pid)
    }
}

fn signal_group(pid: libc::pid_t, sig: i32) {
    // SAFETY: called only with the positive PID of our unreaped group leader.
    unsafe {
        libc::kill(-pid, sig);
    }
}

fn capture(dir: &Path, mut child: Child, writer: &mut Writer) -> io::Result<(&'static str, i32)> {
    let pid = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let mut streams: [Option<&mut dyn Pipe>; 2] = [Some(&mut stdout), Some(&mut stderr)];
    let mut buf = vec![0; 65536];
    let mut leader_exit: Option<Instant> = None;
    let mut term: Option<Instant> = None;
    let mut kill: Option<Instant> = None;
    let mut incomplete = false;
    let mut cancelled = false;
    loop {
        if leader_exit.is_none() && exited(pid)? {
            leader_exit = Some(Instant::now());
            let _ = File::create(dir.join("closed"));
        }
        cancelled |= dir.join("cancel").exists();
        if leader_exit.is_some() && streams.iter().all(Option::is_none) {
            break;
        }
        if leader_exit.is_some_and(|t| t.elapsed() >= GRACE) && !cancelled {
            incomplete = true;
        }
        if (cancelled || incomplete) && term.is_none() {
            signal_group(pid, libc::SIGTERM);
            term = Some(Instant::now());
        }
        if term.is_some_and(|t| t.elapsed() >= GRACE) && kill.is_none() {
            signal_group(pid, libc::SIGKILL);
            kill = Some(Instant::now());
        }
        if kill.is_some_and(|t| t.elapsed() >= GRACE) {
            incomplete = true;
            break;
        }
        if pump(&mut streams, writer, &mut buf).is_err() {
            incomplete = true;
            streams = [None, None];
        }
    }
    // No signals after wait: the kernel may immediately recycle the PGID.
    signal_group(pid, libc::SIGKILL);
    let status = child.wait()?;
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(1));
    Ok(if incomplete {
        ("incomplete", 125)
    } else if cancelled {
        ("cancelled", if code == 0 { 143 } else { code })
    } else if code == 0 {
        ("succeeded", 0)
    } else {
        ("failed", code)
    })
}

pub fn execute(dir: &Path, spec: &Spec, limit: u64) -> Outcome {
    let mut writer = match Writer::new(dir, limit) {
        Ok(w) => w,
        Err(_) => {
            return Outcome {
                status: "incomplete".into(),
                code: 125,
                ended_ms: now(),
                bytes: 0,
            };
        }
    };
    let mut cmd = Command::new(&spec.argv[0]);
    cmd.args(&spec.argv[1..])
        .current_dir(&spec.cwd)
        .env_clear()
        .envs(spec.env.iter().map(|(k, v)| (k, v)))
        .env("VV_POOL_ACTIVE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mask = spec.mask as libc::mode_t;
    // SAFETY: restore only the wrapped command's original umask after fork.
    unsafe {
        cmd.pre_exec(move || {
            libc::umask(mask);
            Ok(())
        });
    }
    let (mut status, mut code) = match cmd.spawn() {
        Ok(child) => capture(dir, child, &mut writer).unwrap_or_else(|_| {
            // A wait failure makes ownership uncertain. Let the coordinator
            // quarantine this slot rather than publish a misleading result.
            std::process::exit(125)
        }),
        Err(err) => {
            let _ = writer.append(true, format!("vv-pool: {err}\n").as_bytes());
            (
                "spawn_error",
                if err.kind() == ErrorKind::NotFound {
                    127
                } else {
                    126
                },
            )
        }
    };
    let bytes = writer.finish().unwrap_or_else(|_| {
        status = "incomplete";
        code = 125;
        0
    });
    Outcome {
        status: status.into(),
        code,
        ended_ms: now(),
        bytes,
    }
}
