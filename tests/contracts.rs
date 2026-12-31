mod support;

use std::{fs, path::Path, process::Command};
use support::*;

#[test]
fn cancellation_after_process_cleanup_is_rejected_during_validation() {
    let fx = Fixture::new();
    let repo = fx.init_repo("validation");
    let wrapper = fx.write_script(
        "git",
        r#"#!/bin/sh
if [ -e "$VV_POOL_HOME/complete" ]; then
    touch "$VV_POOL_HOME/validating"
    n=0
    while [ ! -e "$VV_POOL_HOME/release" ]; do
        n=$((n+1)); [ "$n" -lt 500 ] || exit 1
        sleep .02
    done
fi
exec /usr/bin/git "$@"
"#,
    );
    let path = format!(
        "{}:/usr/bin:/bin",
        Path::new(&wrapper).parent().unwrap().display()
    );
    let id_file = fx.io_path("checking");
    let mut client = fx.spawn(
        &[
            "--dedupe",
            "--id-file",
            id_file.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            "touch \"$VV_POOL_HOME/complete\"",
        ],
        Some(&repo),
        &[("PATH", &path)],
    );
    let id = wait_id_file(&id_file, WAIT);
    assert!(wait_until(WAIT, || fx.home().join("validating").exists()));
    let cancel = fx.run(&["cancel", &id], None, &[]);
    fs::write(fx.home().join("release"), "").unwrap();
    assert!(!cancel.success());
    assert!(client.wait_output(WAIT).success());
}

#[cfg(target_os = "linux")]
#[test]
fn filesystem_write_failure_cannot_be_reported_as_success() {
    // Impose a kernel file-size limit only on the disposable coordinator
    // and its children. Metadata fits; the journal write fails with EFBIG.
    let fx = Fixture::new();
    let mut coordinator = Command::new("/bin/sh");
    fx.configure_env(&mut coordinator);
    let mut child = coordinator
        .current_dir(fx.home())
        .args([
            "-c",
            "trap '' XFSZ; ulimit -f 4; exec \"$1\" __coordinate",
            "sh",
            BIN,
        ])
        .spawn()
        .unwrap();
    assert!(wait_until(SHORT, || fx
        .home()
        .join("control.sock")
        .exists()));
    let file = fx.io_path("limited");
    let output = fx.run(
        &[
            "--id-file",
            file.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            "head -c 8192 /dev/zero",
        ],
        None,
        &[],
    );
    let _ = child.kill();
    child.wait().unwrap();
    assert!(!output.success());
    let id = wait_id_file(&file, SHORT);
    let row = find_run(&fx, &id).unwrap();
    assert_eq!(row["status"], "incomplete");
    assert_ne!(row["code"], 0);
    assert!(row["bytes"].as_u64().unwrap() < 8192);
}

#[test]
fn stable_queued_subscriber_can_supply_the_execution_checkout() {
    let fx = Fixture::with_concurrency(1);
    let repo = fx.init_repo("first");
    let other = fx.worktree_add(&repo, "other", "HEAD");
    let script = fx.barrier_script("hold.sh");
    let mut blocker = fx.spawn_standalone(&script, &[], fx.work(), &[("VV_MARK", "block")], &[]);
    assert!(wait_until(WAIT, || fx.started_count() == 1));
    let path = fx.io_path("queued");
    let mut first = fx.spawn_dedupe(
        &script,
        &["--id-file", path.to_str().unwrap()],
        &repo,
        &[],
        &[],
    );
    let id = wait_id_file(&path, WAIT);
    let mut second = fx.spawn_dedupe(&script, &[], &other, &[], &[]);
    wait_run(&fx, &id, |row| row["requests"] == 2, WAIT);
    fs::write(repo.join("tracked.txt"), "changed").unwrap();
    fx.release("block");
    fx.release("default");
    assert!(blocker.wait_output(WAIT).success());
    assert_eq!(first.wait_output(WAIT).code, Some(125));
    assert!(second.wait_output(WAIT).success());
    assert_eq!(fx.started_marks(), ["block", "default"]);
}

fn xdg(home: &Path, defaults: bool) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env_clear()
        .env("HOME", home)
        .env("PATH", "/usr/bin:/bin");
    if !defaults {
        cmd.env("XDG_CONFIG_HOME", home.join("conf"))
            .env("XDG_DATA_HOME", home.join("data"))
            .env("XDG_CACHE_HOME", home.join("cache"));
    }
    cmd
}

#[test]
fn settings_history_and_expendable_output_use_home_with_or_without_xdg() {
    for defaults in [true, false] {
        let tmp = tempfile::Builder::new()
            .prefix("vp")
            .tempdir_in("/tmp")
            .unwrap();
        let home = tmp.path();
        let config = home.join(".config/vv-pool");
        fs::create_dir_all(&config).unwrap();
        let settings = config.join("config.toml");
        fs::write(&settings, "[pool]\nconcurrency=0\n").unwrap();
        let out = xdg(home, defaults).args(["--", "true"]).output().unwrap();
        assert_eq!(out.status.code(), Some(125));
        assert!(String::from_utf8_lossy(&out.stderr).contains("concurrency"));
        fs::write(settings, "[pool]\nconcurrency=1\n").unwrap();
        let other = home.join("conf/vv-pool");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join("config.toml"), "[pool]\nconcurrency=0\n").unwrap();
        let out = xdg(home, defaults)
            .arg("--id-file")
            .arg(home.join("id"))
            .args(["--", "echo", "hello"])
            .output()
            .unwrap();
        assert_eq!(
            out.stdout,
            b"hello\n",
            "status: {}; stderr: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let id = fs::read_to_string(home.join("id")).unwrap();
        let id = id.trim();
        let run = home.join(".local/share/vv-pool/runs").join(id);
        assert!(run.join("result.json").is_file());
        assert!(!home.join(".vv-pool").exists());
        let journal = home.join(".cache/vv-pool").join(format!("{id}.journal"));
        assert!(journal.is_file());
        assert_eq!(
            xdg(home, !defaults)
                .args(["logs", id])
                .output()
                .unwrap()
                .stdout,
            b"hello\n"
        );
        fs::remove_file(journal).unwrap();
        assert!(
            xdg(home, defaults)
                .args(["wait", id])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(
            !xdg(home, defaults)
                .args(["logs", id])
                .output()
                .unwrap()
                .status
                .success()
        );
    }
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_working_directory() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let fx = Fixture::new();
    let dir = fx.work().join(OsStr::from_bytes(b"work-\xff"));
    fs::create_dir(&dir).unwrap();
    let out = fx.run(&["--", "sh", "-c", "echo ok > proof"], Some(&dir), &[]);
    assert!(out.success(), "{}", out.stderr_text());
    assert_eq!(fs::read(dir.join("proof")).unwrap(), b"ok\n");
}
