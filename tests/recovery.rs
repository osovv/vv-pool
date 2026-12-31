mod support;

use serde_json::json;
use std::{ffi::OsString, fs, io::Write, os::unix::net::UnixStream};
use support::*;

fn coordinator(fx: &Fixture) -> Proc {
    let daemon = fx.spawn(&["__coordinate"], Some(fx.home()), &[]);
    let socket = fx.home().join("control.sock");
    assert!(wait_until(SHORT, || UnixStream::connect(&socket).is_ok()));
    daemon
}

fn send_line(fx: &Fixture, line: &[u8]) -> UnixStream {
    let mut stream = UnixStream::connect(fx.home().join("control.sock")).unwrap();
    stream.set_write_timeout(Some(SHORT)).unwrap();
    stream.set_read_timeout(Some(SHORT)).unwrap();
    stream.write_all(line).unwrap();
    stream
}

fn reply(stream: UnixStream) -> String {
    serde_json::from_reader::<_, Result<String, String>>(stream)
        .unwrap()
        .unwrap()
}

#[test]
fn coordinator_restart_preserves_active_capacity_and_does_not_retry_lost_work() {
    let fx = Fixture::with_concurrency(1);
    let mut daemon = coordinator(&fx);
    let script = fx.barrier_script("hold.sh");
    let mut running = fx.spawn_standalone(&script, &[], fx.work(), &[("VV_MARK", "first")], &[]);
    assert!(wait_until(SHORT, || fx.started_count() == 1));
    let path = fx.io_path("queued");
    let mut queued = fx.spawn_standalone(
        &script,
        &["--id-file", path.to_str().unwrap()],
        fx.work(),
        &[("VV_MARK", "lost")],
        &[],
    );
    let id = wait_id_file(&path, SHORT);
    wait_run(&fx, &id, |v| v["status"] == "queued", SHORT);
    daemon.kill();
    assert_eq!(daemon.wait_output(SHORT).signal, Some(libc::SIGKILL));
    assert!(!queued.wait_output(WAIT).success());
    wait_run(&fx, &id, |v| v["status"] == "lost", SHORT);
    let mut next = fx.spawn_standalone(
        &script,
        &["--id-file", fx.io_path("next").to_str().unwrap()],
        fx.work(),
        &[("VV_MARK", "next")],
        &[],
    );
    let id = wait_id_file(&fx.io_path("next"), SHORT);
    wait_run(&fx, &id, |v| v["status"] == "queued", SHORT);
    fx.release("first");
    assert!(running.wait_output(WAIT).success());
    assert!(wait_until(SHORT, || fx.started_count() == 2));
    fx.release("next");
    assert!(next.wait_output(WAIT).success());
    assert_eq!(fx.started_marks(), ["first", "next"]);
    assert_eq!(fx.peak(), 1);
}

#[test]
fn lost_submit_reply_and_coordinator_crash_do_not_replay_the_request() {
    let fx = Fixture::with_concurrency(1);
    let mut daemon = coordinator(&fx);
    let request = "0123456789abcdef";
    let path = fx.home().join("requests").join(request);
    // Keep the client lease alive independently of the connection.
    let owner = fs::File::create_new(&path).unwrap();
    owner.try_lock().unwrap();
    let argv = [
        OsString::from("/bin/sh"),
        OsString::from(fx.barrier_script("once.sh")),
    ];
    let mut submit = serde_json::to_vec(&json!({"Submit": {
        "request": request, "key": null,
        "spec": {"mask": 0o077, "argv": argv, "cwd": fx.work(), "env": [], "salt": null}
    }}))
    .unwrap();
    submit.push(b'\n');
    drop(send_line(&fx, &submit));
    assert!(wait_until(SHORT, || fx.started_count() == 1));
    let mapping = || {
        serde_json::from_slice::<String>(&fs::read(path.with_extension("json")).unwrap()).unwrap()
    };
    let id = mapping();
    assert_eq!(find_run(&fx, &id).unwrap()["status"], "running");
    daemon.kill();
    assert_eq!(daemon.wait_output(SHORT).signal, Some(libc::SIGKILL));

    let _replacement = coordinator(&fx);
    assert_eq!(mapping(), id);
    assert_eq!(reply(send_line(&fx, &submit)), id);
    fx.release("default");
    assert!(fx.run(&["wait", &id], None, &[]).success());
    // Even after completion this request ID is not a new invocation.
    assert_eq!(reply(send_line(&fx, &submit)), id);
    assert_eq!(runs_list(&fx).len(), 1);
    assert_eq!(find_run(&fx, &id).unwrap()["requests"], 1);
    assert_eq!(fx.started_marks(), ["default"]);
}

fn check_one_remaining_slot(fx: &Fixture) {
    let script = fx.barrier_script("capacity.sh");
    let mut second = fx.spawn_standalone(&script, &[], fx.work(), &[("VV_MARK", "second")], &[]);
    assert!(wait_until(SHORT, || fx
        .started_marks()
        .iter()
        .any(|m| m == "second")));
    let path = fx.io_path("third");
    let mut third = fx.spawn_standalone(
        &script,
        &["--id-file", path.to_str().unwrap()],
        fx.work(),
        &[("VV_MARK", "third")],
        &[],
    );
    let id = wait_id_file(&path, SHORT);
    // Cross an admission tick, not just the transient queued state at submission.
    assert_eq!(reply(send_line(fx, b"\"Ping\"\n")), "ok");
    assert_eq!(find_run(fx, &id).unwrap()["status"], "queued");
    assert!(!fx.started_marks().iter().any(|m| m == "third"));
    fx.release("second");
    assert!(second.wait_output(WAIT).success());
    assert!(wait_until(SHORT, || fx
        .started_marks()
        .iter()
        .any(|m| m == "third")));
    fx.release("third");
    assert!(third.wait_output(WAIT).success());
}

#[test]
fn supervisor_loss_quarantines_only_its_slot() {
    let fx = Fixture::new();
    let path = fx.io_path("lost");
    let script = r#"case "$(ps -ww -p "$PPID" -o command=)" in
        *"__supervise "*) kill -KILL "$PPID" || exit 93 ;;
        *) exit 92 ;;
    esac
    exec /bin/sh "$1" >/dev/null 2>&1"#;
    let out = fx.run(
        &[
            "--id-file",
            path.to_str().unwrap(),
            "--",
            "/bin/sh",
            "-c",
            script,
            "sh",
            &fx.barrier_script("orphan.sh"),
        ],
        None,
        &[("VV_MARK", "orphan")],
    );
    assert_eq!(out.code, Some(125), "{}", out.stderr_text());
    assert!(wait_until(SHORT, || fx.started_marks() == ["orphan"]));
    let id = wait_id_file(&path, SHORT);
    wait_run(&fx, &id, |v| v["status"] == "quarantined", SHORT);
    check_one_remaining_slot(&fx);
    assert_eq!(fx.started_marks(), ["orphan", "second", "third"]);
    assert_eq!(fx.peak(), 2);
    assert_eq!(
        fs::read_to_string(fx.state_file("active")).unwrap().trim(),
        "1"
    );
    fx.release("orphan");
    assert!(wait_until(SHORT, || fs::read_to_string(
        fx.state_file("active")
    )
    .is_ok_and(|s| s.trim() == "0")));
}

const LOST: &str = "abcdef0123456789";

fn unfinished(fx: &Fixture, intent: &str, quarantined: bool) {
    let dir = fx.home().join("runs").join(LOST);
    fs::create_dir_all(&dir).unwrap();
    let run = json!({
        "id": LOST, "command": "sh", "key": null, "created_ms": 1,
        "started_ms": 2, "requests": 1, "slot": 0
    });
    fs::write(dir.join("run.json"), run.to_string()).unwrap();
    fs::write(dir.join("slot"), "").unwrap(); // supervisor guard released
    fs::write(dir.join("intent"), intent).unwrap();
    if quarantined {
        fs::write(dir.join("quarantine"), "").unwrap();
    }
}

fn current_boot() -> String {
    #[cfg(target_os = "linux")]
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id").unwrap();
    #[cfg(target_os = "macos")]
    let boot = {
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "kern.bootsessionuuid"])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout).unwrap()
    };
    assert_eq!(boot.trim().len(), 36);
    boot
}

fn wait_lost(fx: &Fixture) {
    let out = fx.run(&["wait", LOST], None, &[]);
    assert_eq!(out.code, Some(125), "{}", out.stderr_text());
    assert!(out.stderr_text().contains("lost"), "{}", out.stderr_text());
    assert_eq!(find_run(fx, LOST).unwrap()["code"], 125);
}

#[test]
fn empty_launch_intent_does_not_prove_a_reboot() {
    let fx = Fixture::new();
    current_boot();
    unfinished(&fx, "", false);
    let mut daemon = coordinator(&fx);
    wait_lost(&fx);
    assert_eq!(find_run(&fx, LOST).unwrap()["status"], "quarantined");
    // Recovery must not clear an existing quarantine on the same weak evidence.
    daemon.kill();
    assert_eq!(daemon.wait_output(SHORT).signal, Some(libc::SIGKILL));
    check_one_remaining_slot(&fx);
    assert_eq!(find_run(&fx, LOST).unwrap()["status"], "quarantined");
}

#[test]
fn restart_repairs_missing_lost_outcome_without_releasing_quarantine() {
    let fx = Fixture::new();
    unfinished(&fx, &current_boot(), true);
    wait_lost(&fx);
    assert_eq!(find_run(&fx, LOST).unwrap()["status"], "quarantined");
    check_one_remaining_slot(&fx);
}

#[test]
fn different_verified_boot_releases_quarantine() {
    let fx = Fixture::with_concurrency(1);
    let previous = "f27da872-cc49-4be2-8bce-16d880ff0d10\n";
    assert!(!current_boot().trim().eq_ignore_ascii_case(previous.trim()));
    unfinished(&fx, previous, true);
    wait_lost(&fx);
    assert_eq!(find_run(&fx, LOST).unwrap()["status"], "lost");
    assert!(
        fx.run(&["--", "/bin/sh", "-c", "echo resumed > proof"], None, &[])
            .success()
    );
    assert_eq!(
        fs::read_to_string(fx.work().join("proof")).unwrap(),
        "resumed\n"
    );
}
