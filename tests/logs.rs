#[path = "support/mod.rs"]
mod support;

use std::{
    fs,
    io::Read,
    os::unix::fs::PermissionsExt,
    process::Stdio,
    thread,
    time::{Duration, Instant},
};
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

#[test]
fn slow_log_reader_does_not_block_run_completion_or_lose_bytes() {
    let fx = Fixture::new();
    let part1: Vec<u8> = (0..65_536u32).map(|i| ((i * 7 + 3) % 251) as u8).collect();
    let part2: Vec<u8> = (0..65_536u32).map(|i| ((i * 11 + 5) % 251) as u8).collect();
    let p1 = fx.io_path("part1.bin");
    let p2 = fx.io_path("part2.bin");
    fs::write(&p1, &part1).unwrap();
    fs::write(&p2, &part2).unwrap();
    let mut expected = part1.clone();
    expected.extend_from_slice(&part2);

    let state = sh_quote(fx.state().to_str().unwrap());
    let p1q = sh_quote(p1.to_str().unwrap());
    let p2q = sh_quote(p2.to_str().unwrap());
    let content = format!(
        r#"#!/bin/sh
state={state}
cat {p1q}
echo ready > "$state/ready"
i=0
while [ ! -f "$state/release" ] && [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && break
  sleep 0.02
done
cat {p2q}
"#
    );
    let script = fx.write_script("slow.sh", &content);
    let id_path = fx.io_path("slow-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut client = fx.spawn_standalone(&script, &options, fx.work(), &[], &[]);
    let id = wait_id_file(&id_path, SHORT);
    assert!(wait_until(WAIT, || fx.state_file("ready").exists()));

    let mut cmd = fx.command(&["logs", id.as_str(), "--follow", "--stdout"]);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut logs_child = cmd.spawn().expect("spawn slow logs reader");
    let logs_pid = logs_child.id();
    let logs_stdout = logs_child.stdout.take().unwrap();
    let logs_stderr = logs_child.stderr.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        let mut stdout = logs_stdout;
        let mut collected = Vec::new();
        let mut chunk = [0u8; 2048];
        loop {
            match stdout.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    collected.extend_from_slice(&chunk[..n]);
                    thread::sleep(Duration::from_millis(2));
                }
                Err(error) => {
                    let _ = tx.send(Err(error.to_string()));
                    return;
                }
            }
        }
        let _ = tx.send(Ok(collected));
    });

    thread::sleep(Duration::from_millis(50));
    fs::write(fx.state_file("release"), b"").unwrap();
    let started = Instant::now();
    let client_out = client.wait_output(WAIT);
    assert_eq!(client_out.code, Some(0), "{}", client_out.stderr_text());
    assert_eq!(client_out.stdout, expected);
    assert!(client_out.stderr.is_empty());
    assert!(started.elapsed() < WAIT, "run waited for slow reader");

    let collected = match rx.recv_timeout(WAIT) {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(error)) => panic!("slow reader failed: {error}"),
        Err(error) => {
            // SAFETY: test-owned logs process; clean up before failing.
            unsafe {
                libc::kill(logs_pid as i32, libc::SIGKILL);
            }
            panic!("slow reader did not finish: {error}");
        }
    };
    let deadline = Instant::now();
    let status = loop {
        match logs_child.try_wait().expect("poll logs reader") {
            Some(status) => break status,
            None if deadline.elapsed() < SHORT => thread::sleep(Duration::from_millis(10)),
            None => {
                let _ = logs_child.kill();
                panic!("logs reader process did not exit");
            }
        }
    };
    let mut err_bytes = Vec::new();
    let mut stderr = logs_stderr;
    stderr.read_to_end(&mut err_bytes).unwrap();
    reader.join().expect("reader thread");
    assert!(
        status.success(),
        "logs reader exited nonzero: {:?}",
        String::from_utf8_lossy(&err_bytes)
    );
    assert!(
        err_bytes.is_empty(),
        "logs reader stderr: {}",
        String::from_utf8_lossy(&err_bytes)
    );
    assert_eq!(collected, expected);
}

#[test]
fn broken_log_pipe_and_killed_reader_do_not_cancel_run() {
    let fx = Fixture::new();
    let state = sh_quote(fx.state().to_str().unwrap());
    let content = format!(
        r#"#!/bin/sh
state={state}
printf 'first\n'
echo ready > "$state/ready"
i=0
while [ ! -f "$state/release" ] && [ ! -f "$state/release-all" ]; do
  i=$((i+1))
  [ "$i" -gt 3000 ] && break
  sleep 0.02
done
printf 'second\n'
"#
    );
    let script = fx.write_script("disconnect.sh", &content);
    let id_path = fx.io_path("disconnect-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut client = fx.spawn_standalone(&script, &options, fx.work(), &[], &[]);
    let id = wait_id_file(&id_path, SHORT);
    assert!(wait_until(WAIT, || fx.state_file("ready").exists()));

    let mut pipeline = fx.spawn_shell(
        "\"$1\" logs \"$2\" --follow --stdout | head -c 1 >/dev/null",
        &[BIN, id.as_str()],
    );
    let mut reader = fx.spawn(&["logs", id.as_str(), "--follow"], None, &[]);
    thread::sleep(Duration::from_millis(150));
    assert!(reader.is_running(), "logs reader should be waiting");
    reader.kill();
    fs::write(fx.state_file("release"), b"").unwrap();

    let client_out = client.wait_output(WAIT);
    assert_eq!(client_out.code, Some(0), "{}", client_out.stderr_text());
    assert_eq!(client_out.stdout_text(), "first\nsecond\n");

    let pipeline_out = pipeline.wait_output(WAIT);
    assert!(
        pipeline_out.code.is_some(),
        "logs pipeline should finish, code={:?} signal={:?}",
        pipeline_out.code,
        pipeline_out.signal
    );

    let full = fx.run(&["logs", id.as_str(), "--stdout"], None, &[]);
    assert_eq!(full.code, Some(0), "{}", full.stderr_text());
    assert_eq!(full.stdout_text(), "first\nsecond\n");
    let row = wait_run(&fx, &id, |row| row["status"] == "succeeded", WAIT);
    assert_eq!(row["requests"], 1);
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
