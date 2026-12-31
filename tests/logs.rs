#[path = "support/mod.rs"]
mod support;

use std::{fs, io::Read, os::fd::AsRawFd, os::unix::fs::PermissionsExt, thread};
use support::*;

fn sh_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

#[test]
fn logs_preserve_binary_streams_tail_and_result_metadata() {
    let fx = Fixture::new();
    let out_bytes: Vec<u8> = vec![0, 1, 2, b'A', b'\n', 0xff, 0xfe, b'Z', b'\n', 0];
    let err_bytes: Vec<u8> = vec![0x80, b'E', b'\n', 0, b'R', 0xff];
    let out_file = fx.io_path("binary-out");
    let err_file = fx.io_path("binary-err");
    fs::write(&out_file, &out_bytes).unwrap();
    fs::write(&err_file, &err_bytes).unwrap();

    let id_path = fx.io_path("binary-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let out_text = out_file.to_string_lossy().into_owned();
    let err_text = err_file.to_string_lossy().into_owned();
    let command = "cat \"$1\"; cat \"$2\" >&2";
    let args = [
        "--id-file",
        id_text.as_str(),
        "--",
        "/bin/sh",
        "-c",
        command,
        "sh",
        out_text.as_str(),
        err_text.as_str(),
    ];
    let out = fx.run(&args, Some(fx.work()), &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr_text());
    assert_eq!(out.stdout, out_bytes);
    assert_eq!(out.stderr, err_bytes);
    let id = wait_id_file(&id_path, SHORT);

    let run_dir = fx.home().join("runs").join(&id);
    let result_path = run_dir.join("result.json");
    let journal_path = run_dir.join("journal");
    assert!(
        result_path.is_file(),
        "result.json missing at {}",
        result_path.display()
    );
    assert!(
        journal_path.is_file(),
        "journal missing at {}",
        journal_path.display()
    );
    let result: serde_json::Value =
        serde_json::from_slice(&fs::read(&result_path).unwrap()).unwrap();
    assert_eq!(result["status"], "succeeded");
    assert_eq!(result["code"], 0);
    assert_eq!(
        result["bytes"].as_u64().unwrap_or(0),
        fs::metadata(&journal_path).unwrap().len()
    );
    assert_eq!(
        fs::metadata(fx.home()).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&run_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(&result_path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(&journal_path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let stdout_logs = fx.run(&["logs", id.as_str(), "--stdout"], None, &[]);
    assert_eq!(stdout_logs.code, Some(0), "{}", stdout_logs.stderr_text());
    assert_eq!(stdout_logs.stdout, out_bytes);
    assert!(stdout_logs.stderr.is_empty());

    let stderr_logs = fx.run(&["logs", id.as_str(), "--stderr"], None, &[]);
    assert_eq!(stderr_logs.code, Some(0), "{}", stderr_logs.stderr_text());
    assert!(stderr_logs.stdout.is_empty());
    assert_eq!(stderr_logs.stderr, err_bytes);

    let combined = fx.run(&["logs", id.as_str()], None, &[]);
    assert_eq!(combined.code, Some(0));
    assert_eq!(combined.stdout, out_bytes);
    assert_eq!(combined.stderr, err_bytes);

    let tail_id_path = fx.io_path("tail-id");
    let tail_id_text = tail_id_path.to_string_lossy().into_owned();
    let tail_args = [
        "--id-file",
        tail_id_text.as_str(),
        "--",
        "/bin/sh",
        "-c",
        "printf 'l1\\nl2\\nl3\\nl4\\nl5\\n'",
    ];
    let tail_out = fx.run(&tail_args, None, &[]);
    assert_eq!(tail_out.code, Some(0));
    let tail_id = wait_id_file(&tail_id_path, SHORT);
    let full = fx.run(&["logs", tail_id.as_str(), "--stdout"], None, &[]);
    assert_eq!(full.stdout_text(), "l1\nl2\nl3\nl4\nl5\n");
    let tail = fx.run(
        &["logs", tail_id.as_str(), "--tail", "2", "--stdout"],
        None,
        &[],
    );
    assert_eq!(tail.code, Some(0), "{}", tail.stderr_text());
    assert_eq!(tail.stdout_text(), "l4\nl5\n");
    assert!(tail.stderr.is_empty());
}

#[test]
fn logs_follow_replays_snapshot_and_streams_live_without_gaps() {
    let fx = Fixture::new();
    let state = sh_quote(fx.state().to_str().unwrap());
    let content = format!(
        r#"#!/bin/sh
state={state}
printf 'one\n'
printf 'two\n'
echo ready > "$state/ready"
i=0
while [ ! -f "$state/release" ] && [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && break
  sleep 0.02
done
printf 'three\n'
"#
    );
    let script = fx.write_script("follow.sh", &content);
    let id_path = fx.io_path("follow-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut client = fx.spawn_standalone(&script, &options, fx.work(), &[], &[]);
    let id = wait_id_file(&id_path, SHORT);
    assert!(wait_until(WAIT, || fx.state_file("ready").exists()));

    let mut full = fx.spawn(&["logs", id.as_str(), "--follow", "--stdout"], None, &[]);
    let mut tail = fx.spawn(
        &["logs", id.as_str(), "--follow", "--tail", "1", "--stdout"],
        None,
        &[],
    );
    assert!(
        wait_until(SHORT, || {
            fs::read(full.stdout_path())
                .map(|bytes| bytes.ends_with(b"two\n"))
                .unwrap_or(false)
        }),
        "full follower did not replay snapshot before release"
    );
    assert!(
        wait_until(SHORT, || {
            fs::read(tail.stdout_path())
                .map(|bytes| bytes == b"two\n")
                .unwrap_or(false)
        }),
        "tail follower snapshot was not 'two\\n': {:?}",
        fs::read(tail.stdout_path()).unwrap_or_default()
    );
    assert!(full.is_running(), "follow should wait for live output");
    assert!(tail.is_running(), "tail follow should wait for live output");

    fs::write(fx.state_file("release"), b"").unwrap();
    let client_out = client.wait_output(WAIT);
    assert_eq!(client_out.code, Some(0), "{}", client_out.stderr_text());
    assert_eq!(client_out.stdout_text(), "one\ntwo\nthree\n");

    let full_out = full.wait_output(WAIT);
    assert_eq!(full_out.code, Some(0), "{}", full_out.stderr_text());
    assert!(full_out.stderr.is_empty());
    assert_eq!(full_out.stdout_text(), "one\ntwo\nthree\n");

    let tail_out = tail.wait_output(WAIT);
    assert_eq!(tail_out.code, Some(0), "{}", tail_out.stderr_text());
    assert!(tail_out.stderr.is_empty());
    assert_eq!(tail_out.stdout_text(), "two\nthree\n");
}

fn wait_for_full_pipe(writer: &std::io::PipeWriter) {
    let mut fd = libc::pollfd {
        fd: writer.as_raw_fd(),
        events: libc::POLLOUT,
        revents: 0,
    };
    assert!(
        wait_until(SHORT, || {
            // SAFETY: one initialized descriptor borrowed from the live pipe.
            let ready = unsafe { libc::poll(&mut fd, 1, 0) };
            assert!(
                ready >= 0,
                "poll failed: {}",
                std::io::Error::last_os_error()
            );
            ready == 0
        }),
        "stdout never filled the pipe"
    );
}

fn burst_script(fx: &Fixture) -> (String, Vec<u8>) {
    let mut bytes: Vec<u8> = (0..2_097_152u32)
        .map(|i| ((i * 7 + 3) % 251) as u8)
        .collect();
    let data = fx.io_path("burst.bin");
    fs::write(&data, &bytes).unwrap();
    let content = format!(
        r#"#!/bin/sh
state={}
data={}
cat "$data" || exit 1
echo ready > "$state/ready"
i=0
while [ ! -f "$state/release.default" ] && [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && exit 1
  sleep 0.02
done
cat "$data"
"#,
        sh_quote(fx.state().to_str().unwrap()),
        sh_quote(data.to_str().unwrap())
    );
    bytes.extend_from_within(..);
    (fx.write_script("burst.sh", &content), bytes)
}

#[test]
fn slow_log_reader_does_not_block_run_completion_or_lose_bytes() {
    let fx = Fixture::new();
    let (script, expected) = burst_script(&fx);
    let path = fx.io_path("slow-id");
    let mut client = fx.spawn_standalone(
        &script,
        &["--id-file", path.to_str().unwrap()],
        fx.work(),
        &[],
        &[],
    );
    let id = wait_id_file(&path, SHORT);
    assert!(wait_until(WAIT, || fx.state_file("ready").exists()));
    let (mut logs, mut pipe, writer) =
        fx.spawn_piped(&["logs", &id, "--follow", "--stdout"], fx.work());
    wait_for_full_pipe(&writer);
    drop(writer);
    fx.release("default");
    let out = client.wait_output(WAIT);
    assert_eq!(out.code, Some(0), "{}", out.stderr_text());
    assert_eq!(out.stdout, expected);
    assert!(out.stderr.is_empty());
    assert_eq!(find_run(&fx, &id).unwrap()["status"], "succeeded");
    assert!(
        logs.is_running(),
        "reader exited before we drained its pipe"
    );

    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).unwrap();
        tx.send(bytes).unwrap();
    });
    let out = logs.wait_output(WAIT);
    assert_eq!(out.code, Some(0), "{}", out.stderr_text());
    assert!(out.stderr.is_empty());
    assert_eq!(
        rx.recv_timeout(SHORT).expect("reader never saw EOF"),
        expected
    );
    reader.join().unwrap();
}

#[test]
fn sigint_detaches_client_with_blocked_stdout_without_draining() {
    let fx = Fixture::new();
    let (script, _) = burst_script(&fx);
    let path = fx.io_path("blocked-id");
    let (mut client, pipe, writer) = fx.spawn_piped(
        &[
            "--id-file",
            path.to_str().unwrap(),
            "--",
            "/bin/sh",
            &script,
        ],
        fx.work(),
    );
    let id = wait_id_file(&path, SHORT);
    wait_for_full_pipe(&writer);
    assert!(wait_until(WAIT, || fx.state_file("ready").exists()));
    assert!(client.is_running());
    client.send_signal(libc::SIGINT);
    assert_eq!(client.wait_status(SHORT).code(), Some(130));
    drop(pipe);
    wait_run(&fx, &id, |row| row["status"] == "cancelled", WAIT);
}

fn check_prefix(pipe: &mut std::io::PipeReader, prefix: &[u8]) {
    let mut bytes = vec![0; prefix.len()];
    for byte in &mut bytes {
        let mut fd = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one initialized descriptor borrowed from the live pipe.
        assert_eq!(
            unsafe { libc::poll(&mut fd, 1, SHORT.as_millis() as i32) },
            1
        );
        pipe.read_exact(std::slice::from_mut(byte)).unwrap();
    }
    assert_eq!(bytes, prefix);
}

#[test]
fn broken_client_and_log_pipes_leave_late_shared_subscriber_and_replay_intact() {
    let fx = Fixture::new();
    let repo = fx.init_repo("disconnect");
    let state = sh_quote(fx.state().to_str().unwrap());
    let content = format!(
        r#"#!/bin/sh
state={state}
echo 'start binary' >> "$state/events"
printf 'first\000\377\n'
printf 'err\200\000' >&2
i=0
while [ ! -f "$state/release.default" ] && [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && exit 1
  sleep 0.02
done
printf 'second\376\000'
i=0
while [ ! -f "$state/release.finish" ] && [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && exit 1
  sleep 0.02
done
printf '\377end\n' >&2
printf 'last\n'
"#
    );
    let script = fx.write_script("disconnect.sh", &content);
    let path = fx.io_path("disconnect-id");
    let (mut first, mut pipe, writer) = fx.spawn_piped(
        &[
            "--dedupe",
            "--id-file",
            path.to_str().unwrap(),
            "--",
            "/bin/sh",
            &script,
        ],
        &repo,
    );
    drop(writer);
    let id = wait_id_file(&path, SHORT);
    let prefix = b"first\0\xff\n";
    let err_prefix = b"err\x80\0";
    check_prefix(&mut pipe, prefix);
    assert!(wait_until(SHORT, || fs::read(first.stderr_path()).unwrap()
        == err_prefix));

    let late_id = fx.io_path("late-id");
    let mut late = fx.spawn_dedupe(
        &script,
        &["--id-file", late_id.to_str().unwrap()],
        &repo,
        &[],
        &[],
    );
    assert_eq!(wait_id_file(&late_id, SHORT), id);
    assert!(wait_until(SHORT, || fs::read(late.stdout_path()).unwrap()
        == prefix
        && fs::read(late.stderr_path()).unwrap() == err_prefix));
    let (mut logs, mut log_pipe, writer) =
        fx.spawn_piped(&["logs", &id, "--follow", "--stdout"], fx.work());
    drop(writer);
    check_prefix(&mut log_pipe, prefix);
    let mut reader = fx.spawn(&["logs", &id, "--follow"], None, &[]);
    assert!(wait_until(SHORT, || fs::read(reader.stdout_path())
        .unwrap()
        == prefix));
    assert!(reader.is_running());
    reader.kill();
    drop(pipe);
    drop(log_pipe);
    fx.release("default");
    for proc in [&mut first, &mut logs] {
        assert_eq!(proc.wait_status(WAIT).code(), Some(141));
    }
    assert!(late.is_running());
    assert_eq!(find_run(&fx, &id).unwrap()["status"], "running");
    fx.release("finish");
    let out = late.wait_output(WAIT);
    assert_eq!(out.code, Some(0), "{}", out.stderr_text());
    let stdout = b"first\0\xff\nsecond\xfe\0last\n";
    let stderr = b"err\x80\0\xffend\n";
    assert_eq!(out.stdout, stdout);
    assert_eq!(out.stderr, stderr);
    let full = fx.run(&["logs", &id], None, &[]);
    assert_eq!(full.code, Some(0), "{}", full.stderr_text());
    assert_eq!(full.stdout, stdout);
    assert_eq!(full.stderr, stderr);
    assert_eq!(fx.started_marks(), ["binary"]);
    let row = wait_run(&fx, &id, |row| row["status"] == "succeeded", WAIT);
    assert_eq!(row["requests"], 2);
    assert_eq!(row["accepted"], 1);
}

#[test]
fn active_quota_reports_incomplete_non_success_result() {
    let fx =
        Fixture::with_config_text("[pool]\nconcurrency = 2\n[logs]\nmax_run_size = \"1KiB\"\n");
    let data_path = fx.io_path("quota.bin");
    fs::write(&data_path, vec![b'q'; 4096]).unwrap();
    let data_text = data_path.to_string_lossy().into_owned();
    let id_path = fx.io_path("quota-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let args = [
        "--id-file",
        id_text.as_str(),
        "--",
        "/bin/sh",
        "-c",
        "cat \"$1\"",
        "sh",
        data_text.as_str(),
    ];
    let out = fx.run(&args, Some(fx.work()), &[]);
    assert!(!out.success(), "quota failure must not succeed");
    assert_ne!(out.code, Some(0));
    assert!(
        out.stderr_text()
            .to_ascii_lowercase()
            .contains("incomplete"),
        "expected incomplete diagnostic, got: {}",
        out.stderr_text()
    );
    assert!(out.stdout.len() < 4096, "quota should limit output");
    let id = wait_id_file(&id_path, SHORT);
    let row = wait_run(&fx, &id, |row| row["status"] == "incomplete", WAIT);
    assert_ne!(row["code"], 0);
    let result_path = fx.home().join("runs").join(&id).join("result.json");
    let result: serde_json::Value =
        serde_json::from_slice(&fs::read(&result_path).unwrap()).unwrap();
    assert_eq!(result["status"], "incomplete");
    assert_ne!(result["code"], 0);
}

#[test]
fn gc_removes_completed_journal_keeps_result_and_reports_expired_content() {
    let fx = Fixture::with_config_text("[pool]\nconcurrency = 2\n[logs]\nmax_size = \"1B\"\n");
    let id_path = fx.io_path("gc-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let args = [
        "--id-file",
        id_text.as_str(),
        "--",
        "/bin/sh",
        "-c",
        "printf 'gone\\n'",
    ];
    let out = fx.run(&args, None, &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr_text());
    assert_eq!(out.stdout_text(), "gone\n");
    let id = wait_id_file(&id_path, SHORT);
    let run_dir = fx.home().join("runs").join(&id);
    let journal = run_dir.join("journal");
    let result = run_dir.join("result.json");
    assert!(
        wait_until(WAIT, || !journal.exists()),
        "completed journal was not garbage collected"
    );
    assert!(result.is_file(), "result.json must survive journal GC");
    let result_value: serde_json::Value =
        serde_json::from_slice(&fs::read(&result).unwrap()).unwrap();
    assert_eq!(result_value["status"], "succeeded");

    let logs = fx.run(&["logs", id.as_str(), "--stdout"], None, &[]);
    assert!(!logs.success(), "expired journal must not replay silently");
    assert_ne!(logs.code, Some(0));
    assert!(
        logs.stderr_text().to_ascii_lowercase().contains("journal"),
        "expected explicit expired-journal diagnostic, got: {}",
        logs.stderr_text()
    );
    let row = wait_run(&fx, &id, |row| row["status"] == "succeeded", WAIT);
    assert_eq!(row["requests"], 1);
}
