#![allow(dead_code)]

use serde_json::Value;
use std::{
    ffi::OsStr,
    fs::{self, File},
    os::unix::{fs::PermissionsExt, process::ExitStatusExt},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
    time::{Duration, Instant},
};
use tempfile::TempDir;

pub const BIN: &str = env!("CARGO_BIN_EXE_vv-pool");
pub const WAIT: Duration = Duration::from_secs(15);
pub const SHORT: Duration = Duration::from_secs(5);

static NEXT: AtomicU64 = AtomicU64::new(1);

fn test_path() -> std::ffi::OsString {
    std::env::var_os("PATH").unwrap_or_else(|| {
        std::ffi::OsString::from("/usr/local/bin:/opt/homebrew/bin:/usr/bin:/bin")
    })
}

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

pub struct CmdOutput {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl CmdOutput {
    pub fn success(&self) -> bool {
        self.code == Some(0)
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
}

pub struct Proc {
    child: Option<Child>,
    pid: u32,
    status: Option<ExitStatus>,
    out_path: PathBuf,
    err_path: PathBuf,
}

impl Proc {
    fn new(child: Child, out_path: PathBuf, err_path: PathBuf) -> Self {
        let pid = child.id();
        Self {
            child: Some(child),
            pid,
            status: None,
            out_path,
            err_path,
        }
    }

    pub fn stdout_path(&self) -> &Path {
        &self.out_path
    }

    pub fn stderr_path(&self) -> &Path {
        &self.err_path
    }

    pub fn wait_timeout(&mut self, dur: Duration) -> Option<ExitStatus> {
        if let Some(status) = self.status {
            return Some(status);
        }
        let start = Instant::now();
        loop {
            if let Some(child) = self.child.as_mut() {
                match child.try_wait() {
                    Ok(Some(status)) => {
                        self.status = Some(status);
                        self.child = None;
                        return Some(status);
                    }
                    Ok(None) => {}
                    Err(error) => panic!("wait for process {} failed: {error}", self.pid),
                }
            } else {
                return self.status;
            }
            if start.elapsed() >= dur {
                return None;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    pub fn is_running(&mut self) -> bool {
        self.wait_timeout(Duration::ZERO).is_none()
    }

    fn read_outputs(&self) -> (Vec<u8>, Vec<u8>) {
        (
            fs::read(&self.out_path).unwrap_or_default(),
            fs::read(&self.err_path).unwrap_or_default(),
        )
    }

    pub fn wait_status(&mut self, dur: Duration) -> ExitStatus {
        match self.wait_timeout(dur) {
            Some(status) => status,
            None => {
                self.kill();
                let (out, err) = self.read_outputs();
                panic!(
                    "process {} did not exit within {:?}\nstdout:\n{}\nstderr:\n{}",
                    self.pid,
                    dur,
                    String::from_utf8_lossy(&out),
                    String::from_utf8_lossy(&err)
                );
            }
        }
    }

    pub fn wait_output(&mut self, dur: Duration) -> CmdOutput {
        let status = self.wait_status(dur);
        let (stdout, stderr) = self.read_outputs();
        CmdOutput {
            code: status.code(),
            signal: status.signal(),
            stdout,
            stderr,
        }
    }

    pub fn send_signal(&self, signal: i32) {
        // SAFETY: plain kill(2); the caller owns the spawned test process.
        let rc = unsafe { libc::kill(self.pid as libc::pid_t, signal) };
        assert_eq!(
            rc,
            0,
            "kill({}, {}) failed: {}",
            self.pid,
            signal,
            std::io::Error::last_os_error()
        );
    }

    pub fn kill(&mut self) {
        if self.status.is_none()
            && let Some(mut child) = self.child.take()
        {
            let _ = child.kill();
            if let Ok(status) = child.wait() {
                self.status = Some(status);
            }
        }
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        if thread::panicking()
            && let Some(child) = self.child.as_mut()
        {
            eprintln!(
                "fixture process {} before cleanup: {:?}",
                self.pid,
                child.try_wait()
            );
            if let Ok(text) = fs::read_to_string(&self.err_path)
                && text.starts_with("vv-pool:")
            {
                eprintln!("diagnostic: {}", text.chars().take(240).collect::<String>());
            }
        }
        if self.status.is_none()
            && let Some(mut child) = self.child.take()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub struct Fixture {
    home_tmp: TempDir,
    work_tmp: TempDir,
    home: PathBuf,
    work: PathBuf,
    state: PathBuf,
    fake_home: PathBuf,
    tmp: PathBuf,
}

impl Fixture {
    pub fn new() -> Self {
        Self::with_config_text("[pool]\nconcurrency = 2\n")
    }

    pub fn with_concurrency(n: usize) -> Self {
        Self::with_config_text(&format!("[pool]\nconcurrency = {n}\n"))
    }

    pub fn with_config_text(text: &str) -> Self {
        Self::build(Some(text))
    }

    pub fn without_config() -> Self {
        Self::build(None)
    }

    fn build(config: Option<&str>) -> Self {
        let home_tmp = tempfile::Builder::new()
            .prefix("vvpool-home-")
            .tempdir()
            .expect("create home tempdir");
        let work_tmp = tempfile::Builder::new()
            .prefix("vvpool-work-")
            .tempdir()
            .expect("create work tempdir");
        let home = home_tmp.path().to_path_buf();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).expect("chmod fixture home");
        if let Some(text) = config {
            fs::write(home.join("config.toml"), text).expect("write fixture config");
        }
        let work = work_tmp.path().to_path_buf();
        let state = work.join("state");
        let fake_home = work.join("home");
        let tmp = work.join("tmp");
        for dir in [
            &state,
            &fake_home,
            &tmp,
            &work.join("io"),
            &work.join("scripts"),
            &work.join("repos"),
        ] {
            fs::create_dir_all(dir).expect("create fixture directory");
        }
        Self {
            home_tmp,
            work_tmp,
            home,
            work,
            state,
            fake_home,
            tmp,
        }
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    pub fn work(&self) -> &Path {
        &self.work
    }

    pub fn state(&self) -> &Path {
        &self.state
    }

    pub fn io_path(&self, name: &str) -> PathBuf {
        self.work.join("io").join(name)
    }

    pub fn state_file(&self, name: &str) -> PathBuf {
        self.state.join(name)
    }

    pub fn configure_env(&self, cmd: &mut Command) {
        cmd.env_clear();
        cmd.env("PATH", test_path());
        cmd.env("HOME", &self.fake_home);
        cmd.env("TMPDIR", &self.tmp);
        cmd.env("LC_ALL", "C");
        cmd.env("LANG", "C");
        cmd.env("SHELL", "/bin/sh");
        cmd.env("VV_POOL_HOME", &self.home);
        cmd.stdin(Stdio::null());
    }

    pub fn command<S: AsRef<OsStr>>(&self, args: &[S]) -> Command {
        let mut cmd = Command::new(BIN);
        self.configure_env(&mut cmd);
        cmd.args(args.iter().map(|arg| arg.as_ref()));
        cmd.current_dir(&self.work);
        cmd
    }

    pub fn spawn<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        cwd: Option<&Path>,
        envs: &[(&str, &str)],
    ) -> Proc {
        let mut cmd = self.command(args);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        for (key, value) in envs {
            cmd.env(key, value);
        }
        self.capture(cmd, None)
    }

    pub fn spawn_piped(
        &self,
        args: &[&str],
        cwd: &Path,
    ) -> (Proc, std::io::PipeReader, std::io::PipeWriter) {
        let mut cmd = self.command(args);
        cmd.current_dir(cwd);
        let (reader, writer) = std::io::pipe().unwrap();
        let proc = self.capture(cmd, Some(writer.try_clone().unwrap().into()));
        (proc, reader, writer)
    }

    pub(super) fn capture(&self, mut cmd: Command, stdout: Option<Stdio>) -> Proc {
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let out_path = self.work.join("io").join(format!("stdout-{n}"));
        let err_path = self.work.join("io").join(format!("stderr-{n}"));
        cmd.stdout(stdout.unwrap_or_else(|| {
            File::create(&out_path)
                .expect("create stdout capture file")
                .into()
        }));
        cmd.stderr(Stdio::from(
            File::create(&err_path).expect("create stderr capture file"),
        ));
        let child = cmd.spawn().expect("spawn vv-pool client");
        Proc::new(child, out_path, err_path)
    }

    pub fn run<S: AsRef<OsStr>>(
        &self,
        args: &[S],
        cwd: Option<&Path>,
        envs: &[(&str, &str)],
    ) -> CmdOutput {
        let mut proc = self.spawn(args, cwd, envs);
        proc.wait_output(WAIT)
    }

    pub fn write_script(&self, name: &str, content: &str) -> String {
        let path = self.work.join("scripts").join(name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create script parent");
        }
        fs::write(&path, content).expect("write script");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).expect("chmod script");
        path.to_string_lossy().into_owned()
    }

    pub fn barrier_script(&self, name: &str) -> String {
        let template = r#"#!/bin/sh
state=@STATE@
mark="${VV_MARK:-default}"
lock="$state/lock"
i=0
while ! mkdir "$lock" 2>/dev/null; do
  i=$((i+1))
  [ "$i" -gt 1000 ] && break
  sleep 0.005
done
n=$(cat "$state/active" 2>/dev/null || echo 0)
n=$((n+1))
echo "$n" > "$state/active"
maxn=$(cat "$state/peak" 2>/dev/null || echo 0)
if [ "$n" -gt "$maxn" ]; then echo "$n" > "$state/peak"; fi
echo "$$ $mark" >> "$state/pids"
rmdir "$lock" 2>/dev/null || true
echo "start $mark" >> "$state/events"
printf 'out-%s\n' "$mark"
printf 'err-%s\n' "$mark" >&2
i=0
while [ ! -f "$state/release-all" ] && [ ! -f "$state/release.$mark" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && break
  sleep 0.02
done
i=0
while ! mkdir "$lock" 2>/dev/null; do
  i=$((i+1))
  [ "$i" -gt 1000 ] && break
  sleep 0.005
done
echo "end $mark" >> "$state/events"
n=$(cat "$state/active" 2>/dev/null || echo 0)
n=$((n-1))
[ "$n" -lt 0 ] && n=0
echo "$n" > "$state/active"
rmdir "$lock" 2>/dev/null || true
exit "${VV_CODE:-0}"
"#;
        let content = template.replace("@STATE@", &sh_quote(self.state.to_str().unwrap()));
        self.write_script(name, &content)
    }

    pub fn spawn_dedupe(
        &self,
        script: &str,
        options: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
        argv_extra: &[&str],
    ) -> Proc {
        let mut args: Vec<String> = vec!["--dedupe".into()];
        for option in options {
            args.push((*option).into());
        }
        args.push("--".into());
        args.push("/bin/sh".into());
        args.push(script.into());
        for arg in argv_extra {
            args.push((*arg).into());
        }
        self.spawn(&args, Some(cwd), envs)
    }

    pub fn spawn_standalone(
        &self,
        script: &str,
        options: &[&str],
        cwd: &Path,
        envs: &[(&str, &str)],
        argv_extra: &[&str],
    ) -> Proc {
        let mut args: Vec<String> = Vec::new();
        for option in options {
            args.push((*option).into());
        }
        args.push("--".into());
        args.push("/bin/sh".into());
        args.push(script.into());
        for arg in argv_extra {
            args.push((*arg).into());
        }
        self.spawn(&args, Some(cwd), envs)
    }

    pub fn release(&self, mark: &str) {
        fs::write(self.state.join(format!("release.{mark}")), b"").expect("write release file");
    }

    pub fn unrelease(&self) {
        if let Ok(entries) = fs::read_dir(&self.state) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.starts_with("release") {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    fn event_lines(&self) -> Vec<String> {
        fs::read_to_string(self.state.join("events"))
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub fn started_marks(&self) -> Vec<String> {
        self.event_lines()
            .into_iter()
            .filter_map(|line| line.strip_prefix("start ").map(str::to_owned))
            .collect()
    }

    pub fn started_count(&self) -> usize {
        self.started_marks().len()
    }

    pub fn peak(&self) -> usize {
        fs::read_to_string(self.state.join("peak"))
            .ok()
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0)
    }

    pub fn latest_script_pid(&self, mark: &str) -> Option<i32> {
        fs::read_to_string(self.state.join("pids"))
            .ok()?
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let pid = parts.next()?.parse::<i32>().ok()?;
                let found = parts.next()?;
                (found == mark).then_some(pid)
            })
            .next_back()
    }

    pub fn git(&self, repo: &Path, args: &[&str]) -> String {
        let mut cmd = Command::new("git");
        cmd.env_clear();
        cmd.env("PATH", test_path());
        cmd.env("HOME", &self.fake_home);
        cmd.env("TMPDIR", &self.tmp);
        cmd.env("LC_ALL", "C");
        cmd.env("LANG", "C");
        cmd.current_dir(repo);
        cmd.args(args);
        cmd.stdin(Stdio::null());
        let out = cmd.output().expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed in {}: {}",
            args,
            repo.display(),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    pub fn init_repo(&self, name: &str) -> PathBuf {
        let repo = self.work.join("repos").join(name);
        fs::create_dir_all(&repo).expect("create repo dir");
        self.git(&repo, &["init", "-q"]);
        self.git(&repo, &["symbolic-ref", "HEAD", "refs/heads/main"]);
        self.git(&repo, &["config", "user.name", "Test"]);
        self.git(&repo, &["config", "user.email", "test@example.com"]);
        self.git(&repo, &["config", "commit.gpgsign", "false"]);
        self.git(&repo, &["config", "core.autocrlf", "false"]);
        fs::write(repo.join("tracked.txt"), "one\n").expect("write tracked file");
        fs::write(repo.join(".gitignore"), "ignored.txt\n").expect("write .gitignore");
        self.git(&repo, &["add", "."]);
        self.git(&repo, &["commit", "-q", "-m", "initial"]);
        repo
    }

    pub fn commit_all(&self, repo: &Path, message: &str) {
        self.git(repo, &["add", "-A"]);
        self.git(repo, &["commit", "-q", "-m", message]);
    }

    pub fn clone_repo(&self, repo: &Path, name: &str) -> PathBuf {
        let clone = self.work.join("repos").join(name);
        let parent = clone.parent().unwrap();
        let parent_text = parent.to_string_lossy().into_owned();
        let clone_text = clone.to_string_lossy().into_owned();
        let repo_text = repo.to_string_lossy().into_owned();
        self.git(
            Path::new(&parent_text),
            &["clone", "-q", &repo_text, &clone_text],
        );
        self.git(&clone, &["config", "user.name", "Test"]);
        self.git(&clone, &["config", "user.email", "test@example.com"]);
        self.git(&clone, &["config", "commit.gpgsign", "false"]);
        clone
    }

    pub fn worktree_add(&self, repo: &Path, name: &str, rev: &str) -> PathBuf {
        let path = self.work.join("repos").join(name);
        let path_text = path.to_string_lossy().into_owned();
        self.git(repo, &["worktree", "add", "-q", &path_text, rev]);
        path
    }

    pub fn head(&self, repo: &Path) -> String {
        self.git(repo, &["rev-parse", "HEAD"]).trim().to_owned()
    }
}

impl Fixture {
    fn cleanup_cli(&self, root: &Path, args: &[&str]) -> Option<CmdOutput> {
        let mut cmd = self.command(args);
        cmd.env("VV_POOL_HOME", root);
        let mut proc = self.capture(cmd, None);
        if proc.wait_timeout(Duration::from_secs(2)).is_some() {
            Some(proc.wait_output(Duration::ZERO))
        } else {
            proc.kill();
            None
        }
    }
    pub(super) fn cleanup_pool(&self, root: &Path) {
        let _ = fs::write(self.state.join("release-all"), b"");
        let runs_dir = root.join("runs");
        let has_active = fs::read_dir(&runs_dir)
            .map(|entries| {
                entries.flatten().any(|entry| {
                    let dir = entry.path();
                    dir.is_dir()
                        && !dir.join("result.json").exists()
                        && !dir.join("quarantine").exists()
                })
            })
            .unwrap_or(false);
        if has_active
            && let Some(out) = self.cleanup_cli(root, &["runs", "--json"])
            && out.success()
            && let Ok(value) = serde_json::from_slice::<Value>(&out.stdout)
            && let Some(rows) = value["runs"].as_array()
        {
            for row in rows {
                let status = row["status"].as_str().unwrap_or("");
                if matches!(status, "running" | "queued" | "stopping")
                    && let Some(id) = row["id"].as_str()
                {
                    let _ = self.cleanup_cli(root, &["cancel", id]);
                }
            }
            wait_until(Duration::from_secs(3), || {
                fs::read_dir(&runs_dir).is_ok_and(|runs| {
                    runs.flatten()
                        .all(|run| run.path().join("result.json").exists())
                })
            });
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        self.cleanup_pool(&self.home);
        let _ = (&self.home_tmp, &self.work_tmp);
    }
}

pub fn json_value(fx: &Fixture, args: &[&str]) -> Value {
    let out = fx.run(args, None, &[]);
    assert!(
        out.success(),
        "{:?} failed with code {:?}: {}",
        args,
        out.code,
        out.stderr_text()
    );
    serde_json::from_slice(&out.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid JSON from {:?}: {error}\nstdout: {}",
            args,
            out.stdout_text()
        )
    })
}

pub fn runs_list(fx: &Fixture) -> Vec<Value> {
    let value = json_value(fx, &["runs", "--json"]);
    assert_eq!(value["version"], 1, "runs --json version: {value}");
    value["runs"]
        .as_array()
        .unwrap_or_else(|| panic!("runs --json runs is not an array: {value}"))
        .clone()
}

pub fn status_json(fx: &Fixture) -> Value {
    let value = json_value(fx, &["status", "--json"]);
    assert_eq!(value["version"], 1, "status --json version: {value}");
    assert!(
        value["runs"].is_array(),
        "status --json runs is not an array: {value}"
    );
    value
}

pub fn find_run(fx: &Fixture, id: &str) -> Option<Value> {
    runs_list(fx)
        .into_iter()
        .find(|row| row["id"].as_str() == Some(id))
}

pub fn wait_until<F: FnMut() -> bool>(dur: Duration, mut predicate: F) -> bool {
    let start = Instant::now();
    loop {
        if predicate() {
            return true;
        }
        if start.elapsed() >= dur {
            return false;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

pub fn wait_id_file(path: &Path, dur: Duration) -> String {
    let start = Instant::now();
    loop {
        if let Ok(text) = fs::read_to_string(path) {
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
        if start.elapsed() >= dur {
            let errors: Vec<_> = fs::read_dir(path.parent().unwrap())
                .unwrap()
                .flatten()
                .filter(|file| file.file_name().to_string_lossy().starts_with("stderr-"))
                .filter_map(|file| fs::read_to_string(file.path()).ok())
                .filter(|text| text.starts_with("vv-pool:"))
                .map(|text| text.chars().take(240).collect::<String>())
                .collect();
            panic!(
                "id file {} was not written within {dur:?}; client diagnostics: {errors:?}",
                path.display()
            );
        }
        thread::sleep(Duration::from_millis(15));
    }
}

pub fn wait_run<F: Fn(&Value) -> bool>(
    fx: &Fixture,
    id: &str,
    predicate: F,
    dur: Duration,
) -> Value {
    let start = Instant::now();
    let mut last = None;
    loop {
        if let Some(row) = find_run(fx, id) {
            if predicate(&row) {
                return row;
            }
            last = Some(row);
        }
        if start.elapsed() >= dur {
            panic!("run {id} did not reach expected state within {dur:?}; last={last:?}");
        }
        thread::sleep(Duration::from_millis(25));
    }
}

pub fn wait_status_in(fx: &Fixture, id: &str, statuses: &[&str], dur: Duration) -> Value {
    wait_run(
        fx,
        id,
        |row| {
            row["status"]
                .as_str()
                .is_some_and(|status| statuses.contains(&status))
        },
        dur,
    )
}

pub fn wait_script_pid(fx: &Fixture, mark: &str, dur: Duration) -> i32 {
    let start = Instant::now();
    loop {
        if let Some(pid) = fx.latest_script_pid(mark) {
            return pid;
        }
        assert!(
            start.elapsed() < dur,
            "script pid for mark {mark} was not recorded within {dur:?}"
        );
        thread::sleep(Duration::from_millis(15));
    }
}

pub fn is_alive(pid: i32) -> bool {
    // SAFETY: kill(pid, 0) only probes existence.
    let rc = unsafe { libc::kill(pid, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

pub fn wait_dead(pid: i32, dur: Duration) -> bool {
    wait_until(dur, || !is_alive(pid))
}

pub fn assert_shared_pair(
    fx: &Fixture,
    id_file: &Path,
    base_starts: usize,
    mut first: Proc,
    mut second: Proc,
) -> (CmdOutput, CmdOutput) {
    let id = wait_id_file(id_file, SHORT);
    let start = Instant::now();
    loop {
        if let Some(row) = find_run(fx, &id)
            && row["requests"].as_u64().unwrap_or(0) >= 2
            && fx.started_count() == base_starts + 1
        {
            break;
        }
        if fx.started_count() >= base_starts + 2 {
            panic!("dedupe pair ran separately: {:?}", fx.started_marks());
        }
        assert!(
            start.elapsed() < SHORT,
            "dedupe pair did not join one run within {:?}; runs={:?}",
            SHORT,
            runs_list(fx)
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        fx.started_count(),
        base_starts + 1,
        "expected one physical start for shared pair; marks={:?}",
        fx.started_marks()
    );
    fx.release("default");
    let first_out = first.wait_output(WAIT);
    let second_out = second.wait_output(WAIT);
    assert_eq!(fx.started_count(), base_starts + 1);
    (first_out, second_out)
}

pub fn assert_no_share_pair(
    fx: &Fixture,
    base_starts: usize,
    mut first: Proc,
    mut second: Proc,
) -> (CmdOutput, CmdOutput) {
    let start = Instant::now();
    while fx.started_count() < base_starts + 2 {
        assert!(
            start.elapsed() < SHORT,
            "expected two physical starts, saw {:?}",
            fx.started_marks()
        );
        thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        fx.started_count(),
        base_starts + 2,
        "expected exactly two starts; marks={:?}",
        fx.started_marks()
    );
    fx.release("default");
    let first_out = first.wait_output(WAIT);
    let second_out = second.wait_output(WAIT);
    assert_eq!(fx.started_count(), base_starts + 2);
    (first_out, second_out)
}
