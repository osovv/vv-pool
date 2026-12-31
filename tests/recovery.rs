mod support;

use std::fs;
use support::*;

#[test]
fn coordinator_restart_preserves_active_capacity_and_does_not_retry_lost_work() {
    let fx = Fixture::with_concurrency(1);
    // Keep a Child handle to the exact coordinator under test.
    let mut daemon = fx
        .command(&["__coordinate"])
        .current_dir(fx.home())
        .spawn()
        .unwrap();
    assert!(wait_until(SHORT, || fx
        .home()
        .join("control.sock")
        .exists()));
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
    daemon.kill().unwrap();
    daemon.wait().unwrap();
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
fn supervisor_loss_quarantines_only_its_slot() {
    let fx = Fixture::new();
    let path = fx.io_path("lost");
    let script = r#"case "$(ps -p "$PPID" -o command=)" in
        *"__supervise "*) kill -KILL "$PPID" ;;
        *) exit 92 ;;
    esac
    echo done > proof"#;
    let out = fx.run(
        &[
            "--id-file",
            path.to_str().unwrap(),
            "--",
            "/bin/sh",
            "-c",
            script,
        ],
        None,
        &[],
    );
    assert_eq!(out.code, Some(125), "{}", out.stderr_text());
    assert!(wait_until(SHORT, || fs::read_to_string(
        fx.work().join("proof")
    )
    .is_ok()));
    let id = wait_id_file(&path, SHORT);
    wait_run(&fx, &id, |v| v["status"] == "quarantined", SHORT);
    assert!(
        fx.run(&["--", "/bin/sh", "-c", "exit 0"], None, &[])
            .success()
    );
}
