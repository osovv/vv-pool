#[path = "support/mod.rs"]
mod support;

use std::{
    fs, thread,
    time::{Duration, Instant},
};
use support::*;

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn read_pid(path: &std::path::Path, dur: Duration) -> i32 {
    let start = Instant::now();
    loop {
        if let Ok(text) = fs::read_to_string(path)
            && let Ok(pid) = text.trim().parse::<i32>()
        {
            return pid;
        }
        assert!(
            start.elapsed() < dur,
            "pid file {} was not written",
            path.display()
        );
        thread::sleep(Duration::from_millis(15));
    }
}

#[test]
fn cancel_running_run_ignoring_term_escalates_to_kill() {
    let fx = Fixture::new();
    let state = sh_quote(fx.state().to_str().unwrap());
    let content = format!(
        r#"#!/bin/sh
state={state}
trap '' TERM
echo $$ > "$state/pid"
echo ready > "$state/ready"
i=0
while [ "$i" -lt 1200 ] && [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  sleep 0.05
done
"#
    );
    let script = fx.write_script("ignore-term.sh", &content);
    let id_path = fx.io_path("cancel-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut client = fx.spawn_standalone(&script, &options, fx.work(), &[], &[]);
    let id = wait_id_file(&id_path, SHORT);
    assert!(wait_until(WAIT, || fx.state_file("ready").exists()));
    let pid = read_pid(&fx.state_file("pid"), SHORT);
    assert!(is_alive(pid));

    let started = Instant::now();
    let cancel = fx.run(&["cancel", id.as_str()], None, &[]);
    assert_eq!(cancel.code, Some(0), "{}", cancel.stderr_text());
    let out = client.wait_output(WAIT);
    assert!(!out.success(), "cancelled run must not succeed");
    assert_eq!(
        out.code,
        Some(137),
        "TERM-ignoring run should be killed: {}",
        out.stderr_text()
    );
    assert!(
        out.stderr_text().to_ascii_lowercase().contains("cancelled"),
        "expected cancelled diagnostic, got: {}",
        out.stderr_text()
    );
    assert!(
        started.elapsed() < WAIT,
        "cancel escalation must be bounded"
    );
    let row = wait_run(&fx, &id, |row| row["status"] == "cancelled", WAIT);
    assert_eq!(row["code"], 137);
    assert!(wait_dead(pid, SHORT), "run process was not terminated");
    let waited = fx.run(&["wait", id.as_str()], None, &[]);
    assert_eq!(waited.code, Some(137));
}

#[test]
fn cancel_stops_live_descendant_and_rejects_unknown_id() {
    let fx = Fixture::new();
    let state = sh_quote(fx.state().to_str().unwrap());
    let content = format!(
        r#"#!/bin/sh
state={state}
i=0
while [ ! -f "$state/release" ] && [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && break
  sleep 0.02
done &
child=$!
echo "$child" > "$state/desc.pid"
echo ready > "$state/ready"
i=0
while [ ! -f "$state/release" ] && [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && break
  sleep 0.02
done
"#
    );
    let script = fx.write_script("descendant.sh", &content);
    let id_path = fx.io_path("desc-cancel-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut client = fx.spawn_standalone(&script, &options, fx.work(), &[], &[]);
    let id = wait_id_file(&id_path, SHORT);
    assert!(wait_until(WAIT, || fx.state_file("ready").exists()));
    let child_pid = read_pid(&fx.state_file("desc.pid"), SHORT);
    assert!(is_alive(child_pid));

    let cancel = fx.run(&["cancel", id.as_str()], None, &[]);
    assert_eq!(cancel.code, Some(0), "{}", cancel.stderr_text());
    let out = client.wait_output(WAIT);
    assert!(!out.success());
    let row = wait_run(&fx, &id, |row| row["status"] == "cancelled", WAIT);
    assert_eq!(row["requests"], 1);
    assert!(wait_dead(child_pid, SHORT), "descendant survived cancel");

    let unknown = fx.run(&["cancel", "0000000000000000"], None, &[]);
    assert!(!unknown.success());
    assert_ne!(unknown.code, Some(0));
    assert!(!unknown.stderr.is_empty());
}

#[test]
fn leader_exit_with_live_descendant_is_cleaned_up_without_unsafe_slot_reuse() {
    let fx = Fixture::with_concurrency(1);
    let state = sh_quote(fx.state().to_str().unwrap());
    let content = format!(
        r#"#!/bin/sh
state={state}
i=0
while [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && break
  sleep 0.02
done &
child=$!
echo "$child" > "$state/desc.pid"
echo $$ > "$state/leader.pid"
echo ready > "$state/ready"
i=0
while [ ! -f "$state/exit" ] && [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && exit 1
  sleep 0.02
done
exit 0
"#
    );
    let script = fx.write_script("leader-exit.sh", &content);
    let id_path = fx.io_path("leader-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut leader_client = fx.spawn_standalone(&script, &options, fx.work(), &[], &[]);
    let leader_id = wait_id_file(&id_path, SHORT);
    assert!(wait_until(WAIT, || fx.state_file("ready").exists()));
    let child_pid = read_pid(&fx.state_file("desc.pid"), SHORT);
    assert!(is_alive(child_pid));

    // Queue before the leader exits. Check from *inside* the next command,
    // before even recording its start: checking only after both clients
    // finish would miss overlap. Signal zero is a probe, not a cleanup action.
    let barrier = fx.barrier_script("block.sh");
    let probe = format!(
        "if kill -0 {child_pid} 2>/dev/null; then echo overlap >&2; exit 42; fi\nexec /bin/sh {}\n",
        sh_quote(&barrier)
    );
    let block_script = fx.write_script("probe.sh", &probe);
    let block_id_path = fx.io_path("blocker-id");
    let block_id_text = block_id_path.to_string_lossy().into_owned();
    let block_options = ["--id-file", block_id_text.as_str()];
    let mut follower = fx.spawn_standalone(
        &block_script,
        &block_options,
        fx.work(),
        &[("VV_MARK", "next")],
        &[],
    );
    let follower_id = wait_id_file(&block_id_path, SHORT);
    wait_run(&fx, &follower_id, |row| row["status"] == "queued", SHORT);
    let leader_pid = read_pid(&fx.state_file("leader.pid"), SHORT);
    fs::write(fx.state_file("exit"), b"").unwrap();
    // Reparenting independently observes leader exit even if not yet reaped.
    assert!(
        wait_until(SHORT, || {
            let out = std::process::Command::new("ps")
                .args(["-o", "ppid=", "-p", &child_pid.to_string()])
                .output()
                .unwrap();
            out.status.success()
                && String::from_utf8_lossy(&out.stdout)
                    .trim()
                    .parse::<i32>()
                    .is_ok_and(|ppid| ppid != leader_pid)
        }),
        "leader did not exit while descendant held the pipes"
    );
    assert!(is_alive(child_pid));
    assert_eq!(
        fx.started_count(),
        0,
        "queued run started while descendant lived"
    );
    let follower_row = find_run(&fx, &follower_id).expect("queued run visible");
    assert_eq!(follower_row["status"], "queued");

    let cancel = fx.run(&["cancel", leader_id.as_str()], None, &[]);
    assert_eq!(cancel.code, Some(0), "{}", cancel.stderr_text());

    let leader_out = leader_client.wait_output(WAIT);
    assert_eq!(leader_out.code, Some(143), "{}", leader_out.stderr_text());
    assert!(leader_out.stderr_text().contains("cancelled"));
    let row = wait_status_in(&fx, &leader_id, &["cancelled"], WAIT);
    assert_eq!(row["code"], 143);
    assert!(
        wait_dead(child_pid, SHORT),
        "descendant must be terminated before slot release"
    );

    assert!(
        wait_until(WAIT, || fx.started_count() == 1 || !follower.is_running()),
        "slot was not released after group termination: {:?}",
        fx.started_marks()
    );
    fx.release("next");
    let out = follower.wait_output(WAIT);
    assert_eq!(out.code, Some(0), "{}", out.stderr_text());
    assert_eq!(fx.started_marks(), vec!["next".to_owned()]);
    assert_eq!(out.stdout_text(), "out-next\n");
    let follower_row = wait_run(&fx, &follower_id, |row| row["status"] == "succeeded", WAIT);
    assert_eq!(follower_row["requests"], 1);
}

#[test]
fn killed_standalone_owner_stops_run_and_group() {
    let fx = Fixture::new();
    let script = fx.barrier_script("block.sh");
    let id_path = fx.io_path("kill-owner-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut client =
        fx.spawn_standalone(&script, &options, fx.work(), &[("VV_MARK", "owner")], &[]);
    let id = wait_id_file(&id_path, SHORT);
    assert!(wait_until(WAIT, || fx.started_count() == 1));
    let pid = wait_script_pid(&fx, "owner", SHORT);
    assert!(is_alive(pid));

    client.kill();
    let row = wait_run(&fx, &id, |row| row["status"] == "cancelled", WAIT);
    assert_eq!(row["requests"], 1);
    assert!(
        wait_dead(pid, SHORT),
        "standalone group survived owner death"
    );
    assert_eq!(fx.started_count(), 1);
}

#[test]
fn standalone_sigint_returns_130_and_stops_group() {
    let fx = Fixture::new();
    let script = fx.barrier_script("block.sh");
    let id_path = fx.io_path("sigint-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut client = fx.spawn_standalone(&script, &options, fx.work(), &[("VV_MARK", "sig")], &[]);
    let id = wait_id_file(&id_path, SHORT);
    assert!(wait_until(WAIT, || fx.started_count() == 1));
    let pid = wait_script_pid(&fx, "sig", SHORT);

    client.send_signal(libc::SIGINT);
    let out = client.wait_output(WAIT);
    assert_eq!(
        out.code,
        Some(130),
        "Ctrl+C must return 130: {}",
        out.stderr_text()
    );
    let row = wait_run(&fx, &id, |row| row["status"] == "cancelled", WAIT);
    assert_eq!(row["requests"], 1);
    assert!(wait_dead(pid, SHORT), "standalone group survived Ctrl+C");
}

#[test]
fn shared_run_survives_first_last_and_interrupting_clients_and_accepts_live_join() {
    let fx = Fixture::new();
    let repo = fx.init_repo("shared-life");
    let script = fx.barrier_script("block.sh");
    let id_path = fx.io_path("shared-life-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];

    let mut first = fx.spawn_dedupe(&script, &options, &repo, &[], &[]);
    let id = wait_id_file(&id_path, SHORT);
    wait_run(&fx, &id, |row| row["status"] == "running", WAIT);
    assert!(wait_until(WAIT, || fx.started_count() == 1));
    let pid = wait_script_pid(&fx, "default", SHORT);

    // Kill the first requester: the shared run continues.
    first.kill();
    thread::sleep(Duration::from_millis(120));
    assert!(is_alive(pid), "shared run stopped when first client died");
    assert_eq!(find_run(&fx, &id).unwrap()["status"], "running");

    // Second requester interrupts with Ctrl+C: returns 130, run continues.
    let mut second = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    wait_run(
        &fx,
        &id,
        |row| row["requests"].as_u64().unwrap_or(0) >= 2,
        WAIT,
    );
    second.send_signal(libc::SIGINT);
    let second_out = second.wait_output(WAIT);
    assert_eq!(second_out.code, Some(130));
    assert!(is_alive(pid), "shared run stopped on requester interrupt");
    assert_eq!(find_run(&fx, &id).unwrap()["status"], "running");

    // Third requester is the last one and is killed: the shared run continues.
    let mut third = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    wait_run(
        &fx,
        &id,
        |row| row["requests"].as_u64().unwrap_or(0) >= 3,
        WAIT,
    );
    third.kill();
    thread::sleep(Duration::from_millis(120));
    assert!(is_alive(pid), "shared run stopped when last client died");
    assert_eq!(find_run(&fx, &id).unwrap()["status"], "running");

    // A later live requester joins the already started shared run.
    let mut fourth = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    wait_run(
        &fx,
        &id,
        |row| row["requests"].as_u64().unwrap_or(0) >= 4,
        WAIT,
    );
    fx.release("default");
    let fourth_out = fourth.wait_output(WAIT);
    assert_eq!(fourth_out.code, Some(0), "{}", fourth_out.stderr_text());
    assert_eq!(fourth_out.stdout, b"out-default\n");
    assert_eq!(
        fx.started_count(),
        1,
        "live join must not start a second process"
    );
    let row = wait_run(
        &fx,
        &id,
        |row| row["status"] == "succeeded" && row["accepted"].as_u64() == Some(1),
        WAIT,
    );
    assert_eq!(row["requests"], 4);
    assert_eq!(row["accepted"], 1);
    let logs = fx.run(&["logs", id.as_str(), "--stdout"], None, &[]);
    assert_eq!(logs.code, Some(0));
    assert_eq!(logs.stdout, b"out-default\n");
}

#[test]
fn killing_last_queued_requester_drops_pending_run() {
    let fx = Fixture::with_concurrency(1);
    let script = fx.barrier_script("block.sh");
    let mut blocker = fx.spawn_standalone(&script, &[], fx.work(), &[("VV_MARK", "block")], &[]);
    assert!(wait_until(WAIT, || fx.started_count() == 1));

    let id_path = fx.io_path("queued-kill-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut queued =
        fx.spawn_standalone(&script, &options, fx.work(), &[("VV_MARK", "queued")], &[]);
    let id = wait_id_file(&id_path, WAIT);
    wait_run(&fx, &id, |row| row["status"] == "queued", WAIT);
    queued.kill();

    let row = wait_run(&fx, &id, |row| row["status"] == "cancelled", WAIT);
    assert_eq!(row["requests"], 1);
    assert_eq!(row["accepted"], 0);
    fx.release("block");
    assert_eq!(blocker.wait_output(WAIT).code, Some(0));
    fx.release("queued");
    thread::sleep(Duration::from_millis(150));
    assert_eq!(
        fx.started_marks(),
        vec!["block".to_owned()],
        "dropped queued run must never start"
    );
}

#[test]
fn cancel_queued_run_fails_client_and_never_starts_command() {
    let fx = Fixture::with_concurrency(1);
    let script = fx.barrier_script("block.sh");
    let mut blocker = fx.spawn_standalone(&script, &[], fx.work(), &[("VV_MARK", "block")], &[]);
    assert!(wait_until(WAIT, || fx.started_count() == 1));

    let id_path = fx.io_path("queued-cancel-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut queued =
        fx.spawn_standalone(&script, &options, fx.work(), &[("VV_MARK", "queued")], &[]);
    let id = wait_id_file(&id_path, WAIT);
    wait_run(&fx, &id, |row| row["status"] == "queued", WAIT);

    let cancel = fx.run(&["cancel", id.as_str()], None, &[]);
    assert_eq!(cancel.code, Some(0), "{}", cancel.stderr_text());
    let out = queued.wait_output(WAIT);
    assert!(!out.success(), "cancelled queued client must fail");
    assert_eq!(out.code, Some(125));
    assert!(
        out.stderr_text().to_ascii_lowercase().contains("cancelled"),
        "expected cancelled diagnostic, got: {}",
        out.stderr_text()
    );
    let row = wait_run(&fx, &id, |row| row["status"] == "cancelled", WAIT);
    assert_eq!(row["code"], 125);
    fx.release("block");
    assert_eq!(blocker.wait_output(WAIT).code, Some(0));
    fx.release("queued");
    thread::sleep(Duration::from_millis(120));
    assert_eq!(fx.started_marks(), vec!["block".to_owned()]);
}

#[test]
fn nested_invocation_fails_fast_with_diagnostic() {
    let fx = Fixture::new();
    let args = [
        "--",
        "/bin/sh",
        "-c",
        "exec \"$VV_BIN\" -- /bin/sh -c 'echo inner-ran'",
        "sh",
    ];
    let out = fx.run(&args, Some(fx.work()), &[("VV_BIN", BIN)]);
    assert!(!out.success(), "nested run must fail");
    assert_eq!(out.code, Some(125));
    assert!(
        !out.stdout_text().contains("inner-ran"),
        "nested command was executed: {}",
        out.stdout_text()
    );
    assert!(
        out.stderr_text().to_ascii_lowercase().contains("nested"),
        "expected nesting diagnostic, got: {}",
        out.stderr_text()
    );
    let runs = runs_list(&fx);
    assert_eq!(
        runs.len(),
        1,
        "nested invocation must not create a second run: {runs:?}"
    );
    assert_eq!(runs[0]["status"], "failed");
    assert_eq!(runs[0]["code"], 125);
}

#[test]
fn joining_a_run_racing_with_cancel_finishes_without_hanging() {
    check_join_cancel(JoinOrder::Concurrent);
}

#[test]
fn joining_before_cancel_receives_same_cancellation() {
    check_join_cancel(JoinOrder::Before);
}

#[test]
fn joining_after_cancel_starts_fresh_run() {
    check_join_cancel(JoinOrder::After);
}

enum JoinOrder {
    Before,
    Concurrent,
    After,
}

fn check_join_cancel(order: JoinOrder) {
    let fx = Fixture::new();
    let repo = fx.init_repo("race-repo");
    let script = fx.barrier_script("block.sh");
    let id_path = fx.io_path("race-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];

    let mut owner = fx.spawn_dedupe(&script, &options, &repo, &[], &[]);
    let id = wait_id_file(&id_path, SHORT);
    wait_run(&fx, &id, |row| row["status"] == "running", WAIT);
    assert!(wait_until(WAIT, || fx.started_count() == 1));

    let join_path = fx.io_path("join-id");
    let join = || {
        fx.spawn_dedupe(
            &script,
            &["--id-file", join_path.to_str().unwrap()],
            &repo,
            &[],
            &[],
        )
    };
    let cancel = || {
        let out = fx.run(&["cancel", &id], None, &[]);
        assert_eq!(out.code, Some(0), "{}", out.stderr_text());
    };
    let mut joiner = match order {
        JoinOrder::After => {
            cancel();
            join()
        }
        JoinOrder::Before | JoinOrder::Concurrent => {
            let proc = join();
            if matches!(order, JoinOrder::Before) {
                assert_eq!(wait_id_file(&join_path, SHORT), id);
            }
            cancel();
            proc
        }
    };
    let join_id = wait_id_file(&join_path, SHORT);
    if matches!(order, JoinOrder::After) {
        assert_ne!(join_id, id);
    }
    let owner_out = owner.wait_output(WAIT);
    assert_eq!(owner_out.code, Some(143), "{}", owner_out.stderr_text());
    assert!(owner_out.stderr_text().contains("cancelled"));
    let row = wait_status_in(&fx, &id, &["cancelled"], WAIT);
    assert_eq!(row["code"], 143);
    assert_eq!(row["accepted"], 0);
    if join_id == id {
        let out = joiner.wait_output(WAIT);
        assert_eq!(out.code, owner_out.code);
        assert!(out.stderr_text().contains("cancelled"));
        assert_eq!(row["requests"], 2);
        assert_eq!(fx.started_count(), 1);
    } else {
        assert_eq!(row["requests"], 1);
        assert!(wait_until(WAIT, || fx.started_count() == 2));
        fx.release("default");
        let out = joiner.wait_output(WAIT);
        assert_eq!(out.code, Some(0), "{}", out.stderr_text());
        assert_eq!(out.stdout, b"out-default\n");
        assert_eq!(out.stderr, b"err-default\n");
        let fresh = wait_status_in(&fx, &join_id, &["succeeded"], WAIT);
        assert_eq!(fresh["requests"], 1);
        assert_eq!(fresh["accepted"], 1);
        assert_eq!(fresh["code"], 0);
        assert_eq!(fx.started_count(), 2);
    }
}

#[test]
fn nonzero_signal_and_wrapper_failures_preserve_exit_codes() {
    let fx = Fixture::new();
    let script7 = fx.write_script(
        "exit7.sh",
        "#!/bin/sh\nprintf 'out7\\n'\nprintf 'err7\\n' >&2\nexit 7\n",
    );
    let id_path = fx.io_path("exit7-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let out = fx.run(
        &[
            "--id-file",
            id_text.as_str(),
            "--",
            "/bin/sh",
            script7.as_str(),
        ],
        Some(fx.work()),
        &[],
    );
    assert_eq!(out.code, Some(7), "{}", out.stderr_text());
    assert_eq!(out.stdout_text(), "out7\n");
    assert_eq!(out.stderr_text(), "err7\n");
    let id = wait_id_file(&id_path, SHORT);
    let row = wait_run(&fx, &id, |row| row["status"] == "failed", WAIT);
    assert_eq!(row["code"], 7);
    assert_eq!(row["accepted"], 1);
    let result: serde_json::Value = serde_json::from_slice(
        &fs::read(fx.home().join("runs").join(&id).join("result.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(result["status"], "failed");
    assert_eq!(result["code"], 7);
    let wait = fx.run(&["wait", id.as_str()], None, &[]);
    assert_eq!(wait.code, Some(7));
    let wait_again = fx.run(&["wait", id.as_str()], None, &[]);
    assert_eq!(
        wait_again.code,
        Some(7),
        "wait must report historical outcome"
    );
    let logs_out = fx.run(&["logs", id.as_str(), "--stdout"], None, &[]);
    assert_eq!(logs_out.stdout_text(), "out7\n");
    let logs_err = fx.run(&["logs", id.as_str(), "--stderr"], None, &[]);
    assert_eq!(logs_err.stderr_text(), "err7\n");
    assert!(logs_err.stdout.is_empty());

    let script_signal = fx.write_script("signal.sh", "#!/bin/sh\nkill -TERM $$\n");
    let sig_id_path = fx.io_path("signal-id");
    let sig_id_text = sig_id_path.to_string_lossy().into_owned();
    let sig_out = fx.run(
        &[
            "--id-file",
            sig_id_text.as_str(),
            "--",
            "/bin/sh",
            script_signal.as_str(),
        ],
        Some(fx.work()),
        &[],
    );
    assert_eq!(
        sig_out.code,
        Some(143),
        "signalled child should map to 128+signal"
    );
    let sig_id = wait_id_file(&sig_id_path, SHORT);
    let sig_row = wait_run(&fx, &sig_id, |row| row["status"] == "failed", WAIT);
    assert_eq!(sig_row["code"], 143);
    let sig_wait = fx.run(&["wait", sig_id.as_str()], None, &[]);
    assert_eq!(sig_wait.code, Some(143));

    let missing = fx.run(
        &["--", "/definitely/not/a/real/vv-pool-command"],
        Some(fx.work()),
        &[],
    );
    assert!(!missing.success(), "missing executable must fail");
    assert_eq!(missing.code, Some(127));
    assert!(
        missing.stderr_text().contains("vv-pool"),
        "wrapper failure needs a diagnostic, got: {}",
        missing.stderr_text()
    );
    let rows = runs_list(&fx);
    let missing_row = rows
        .iter()
        .find(|row| row["status"] == "spawn_error")
        .unwrap_or_else(|| panic!("missing run entry for spawn failure: {rows:?}"));
    assert_eq!(missing_row["code"], 127);
    assert_eq!(missing_row["accepted"], 0);

    let unknown = "0000000000000000";
    for args in [
        vec!["wait", unknown],
        vec!["logs", unknown, "--stdout"],
        vec!["inspect", unknown],
    ] {
        let out = fx.run(&args, None, &[]);
        assert!(!out.success(), "{args:?} must fail for unknown id");
        assert_ne!(out.code, Some(0));
        assert!(!out.stderr.is_empty(), "{args:?} needs diagnostic");
    }
}

#[test]
fn wait_blocks_on_historical_outcome_and_reader_disconnect_is_observation_only() {
    let fx = Fixture::new();
    let script = fx.barrier_script("block.sh");

    let id_path = fx.io_path("wait-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut client = fx.spawn_standalone(&script, &options, fx.work(), &[("VV_MARK", "one")], &[]);
    let id = wait_id_file(&id_path, SHORT);
    assert!(wait_until(WAIT, || fx.started_count() == 1));

    let mut waiter = fx.spawn(&["wait", id.as_str()], None, &[]);
    thread::sleep(Duration::from_millis(180));
    assert!(waiter.is_running(), "wait returned before the run finished");
    fx.release("one");
    assert_eq!(client.wait_output(WAIT).code, Some(0));
    let waited = waiter.wait_output(WAIT);
    assert_eq!(waited.code, Some(0));
    assert_eq!(fx.started_count(), 1);

    let historical = fx.run(&["wait", id.as_str()], None, &[]);
    assert_eq!(
        historical.code,
        Some(0),
        "wait after completion reads historical outcome"
    );
    assert_eq!(fx.started_count(), 1, "wait must not resubmit the command");

    fx.unrelease();
    let id2_path = fx.io_path("wait-id-2");
    let id2_text = id2_path.to_string_lossy().into_owned();
    let options2 = ["--id-file", id2_text.as_str()];
    let mut client2 =
        fx.spawn_standalone(&script, &options2, fx.work(), &[("VV_MARK", "two")], &[]);
    let id2 = wait_id_file(&id2_path, SHORT);
    assert!(wait_until(WAIT, || fx.started_count() == 2));
    let mut waiter2 = fx.spawn(&["wait", id2.as_str()], None, &[]);
    thread::sleep(Duration::from_millis(150));
    assert!(waiter2.is_running());
    waiter2.kill();
    thread::sleep(Duration::from_millis(100));
    assert_eq!(find_run(&fx, &id2).unwrap()["status"], "running");
    fx.release("two");
    let out2 = client2.wait_output(WAIT);
    assert_eq!(out2.code, Some(0), "killed wait reader must not cancel run");
    let row2 = wait_run(&fx, &id2, |row| row["status"] == "succeeded", WAIT);
    assert_eq!(row2["requests"], 1);
}
