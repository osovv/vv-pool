use crate::{identity, model::*, store::*, supervisor};
use anyhow::{Result, ensure};
use std::{
    fs::{self, File},
    io::{self, Write},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    path::Path,
    process::Stdio,
    thread,
    time::Duration,
};

// Keep the same open file description locked across exec: there must be no
// interval where a new coordinator can mistake an admitted run for a dead one.
pub fn launch(root: &Path, run: &Run, owner: &str, spec: &Spec, max: u64) -> Result<()> {
    let dir = root.join("runs").join(&run.id);
    let guard = lock(&dir.join("slot"))?.ok_or_else(|| anyhow::anyhow!("slot already locked"))?;
    let fd = guard.as_raw_fd();
    let mut cmd = internal(root, "__supervise")?;
    cmd.args([&run.id, owner, &fd.to_string(), &max.to_string()])
        .stdin(Stdio::piped());
    // SAFETY: only async-signal-safe fcntl between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            if libc::fcntl(fd, libc::F_SETFD, 0) == -1 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let data = serde_json::to_vec(spec)?;
    let mut child = cmd.spawn()?;
    let mut input = child.stdin.take().unwrap();
    thread::spawn(move || {
        let _ = child.wait();
    });
    input.write_all(&data)?;
    Ok(())
}

pub fn supervise(root: &Path, args: &[String]) -> Result<()> {
    ensure!(
        args.len() == 4 && valid_id(&args[0]) && valid_id(&args[1]),
        "invalid supervisor arguments"
    );
    let dir = root.join("runs").join(&args[0]);
    let owner = &args[1];
    let fd: i32 = args[2].parse()?;
    let max = args[3].parse()?;
    // SAFETY: the parent explicitly transferred this descriptor to this
    // internal entry point. Never let the actual command inherit it.
    ensure!(
        fd >= 3 && unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
        "missing run lock"
    );
    let _guard = unsafe { File::from_raw_fd(fd) };
    let run: Run = read(&dir.join("run.json"))?;
    let spec: Spec = match serde_json::from_reader(io::stdin().lock()) {
        Ok(s) => s,
        Err(_) => return failed(&dir, "lost"),
    };
    if run.key.is_some() && identity::key(&spec) != run.key {
        return failed(&dir, "stale");
    }
    if run.key.is_none() {
        let (root, dir, owner) = (root.to_owned(), dir.clone(), owner.clone());
        thread::spawn(move || {
            while owner_alive(&root, &owner) {
                thread::sleep(Duration::from_millis(40));
            }
            let _ = File::create(dir.join("cancel"));
        });
    }
    if dir.join("cancel").exists() {
        return failed(&dir, "cancelled");
    }
    // After intent, supervisor death can leave a live process group.
    fs::write(dir.join("intent"), boot_id())?;
    let mut outcome = supervisor::execute(&dir, &spec, max);
    File::create(dir.join("closed"))?;
    if run.key.is_some()
        && identity::key(&spec) != run.key
        && matches!(outcome.status.as_str(), "succeeded" | "failed")
    {
        outcome.status = "stale".into();
        outcome.code = 125;
    }
    save(&dir.join("result.json"), &outcome)
}

pub fn boot_id() -> String {
    #[cfg(target_os = "linux")]
    return fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap_or_default();
    #[cfg(target_os = "macos")]
    return std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
}
