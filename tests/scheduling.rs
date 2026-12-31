#[path = "support/mod.rs"]
mod support;

use std::{fs, thread, time::Duration};
use support::*;

#[test]
fn ten_standalone_requests_are_fifo_and_peak_at_two() {
    let fx = Fixture::new();
    let script = fx.barrier_script("block.sh");
    let mut procs = Vec::new();
    let mut ids = Vec::new();

    for i in 1..=10 {
        let mark = i.to_string();
        let id_path = fx.io_path(&format!("id-{i}"));
        let id_path_text = id_path.to_string_lossy().into_owned();
        let options = ["--id-file", id_path_text.as_str()];
        let proc = fx.spawn_standalone(
            &script,
            &options,
            fx.work(),
            &[("VV_MARK", mark.as_str())],
            &[],
        );
        let id = wait_id_file(&id_path, WAIT);
        ids.push(id);
        procs.push(proc);
    }

    assert!(
        wait_until(WAIT, || fx.started_count() >= 2),
        "two runs did not start: {:?}",
        fx.started_marks()
    );
    // Both initial slots are free. The OS may schedule either command first.
    let mut initial = fx.started_marks();
    initial.sort();
    assert_eq!(initial, ["1", "2"]);
    assert_eq!(
        fx.started_count(),
        2,
        "only two runs may start while stalled"
    );
    assert_eq!(
        fx.peak(),
        2,
        "external peak concurrency must be exactly two"
    );

    assert_eq!(
        ids.iter().collect::<std::collections::BTreeSet<_>>().len(),
        10,
        "each standalone request needs its own id: {ids:?}"
    );

    for i in 1..=8 {
        fx.release(&i.to_string());
        let expected = i + 2;
        assert!(
            wait_until(WAIT, || fx.started_count() == expected),
            "run {expected} did not start after releasing {i}: {:?}",
            fx.started_marks()
        );
        assert_eq!(
            fx.started_marks().last().map(String::as_str),
            Some(expected.to_string().as_str()),
            "FIFO order violated at start {expected}"
        );
        assert_eq!(fx.peak(), 2);
    }
    assert_eq!(fx.started_count(), 10, "all ten runs should have started");
    assert_eq!(
        &fx.started_marks()[2..],
        (3..=10).map(|i| i.to_string()).collect::<Vec<_>>()
    );

    fx.release("9");
    fx.release("10");

    for (index, proc) in procs.iter_mut().enumerate() {
        let mark = index + 1;
        let out = proc.wait_output(WAIT);
        assert_eq!(
            out.code,
            Some(0),
            "standalone run {mark} failed: {}",
            out.stderr_text()
        );
        assert_eq!(out.stdout_text(), format!("out-{mark}\n"));
        assert_eq!(out.stderr_text(), format!("err-{mark}\n"));
    }
    assert_eq!(fx.started_count(), 10);
    assert_eq!(fx.peak(), 2);
}

#[test]
fn missing_config_defaults_to_two_slots() {
    let fx = Fixture::without_config();
    let script = fx.barrier_script("block.sh");
    let mut procs = Vec::new();
    for mark in ["1", "2", "3"] {
        let id_path = fx.io_path(&format!("id-{mark}"));
        let id_text = id_path.to_string_lossy().into_owned();
        let options = ["--id-file", id_text.as_str()];
        procs.push(fx.spawn_standalone(&script, &options, fx.work(), &[("VV_MARK", mark)], &[]));
        let _ = wait_id_file(&id_path, WAIT);
    }
    assert!(wait_until(WAIT, || fx.started_count() == 2));
    let mut initial = fx.started_marks();
    initial.sort();
    assert_eq!(initial, ["1", "2"]);
    assert_eq!(fx.started_count(), 2, "default concurrency must be two");
    assert_eq!(fx.peak(), 2);

    fx.release("1");
    assert!(wait_until(WAIT, || fx.started_count() == 3));
    fx.release("2");
    fx.release("3");

    for proc in &mut procs {
        let out = proc.wait_output(WAIT);
        assert_eq!(out.code, Some(0));
    }
    assert_eq!(fx.peak(), 2);
}

#[test]
fn ten_overlapping_dedupe_requests_share_one_start_and_next_starts_again() {
    let fx = Fixture::new();
    let repo = fx.init_repo("dedupe-repo");
    let script = fx.barrier_script("block.sh");
    let id_path = fx.io_path("shared-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];

    let mut procs = Vec::new();
    procs.push(fx.spawn_dedupe(&script, &options, &repo, &[], &[]));
    for _ in 1..10 {
        procs.push(fx.spawn_dedupe(&script, &[], &repo, &[], &[]));
    }

    let id = wait_id_file(&id_path, WAIT);
    assert!(
        wait_until(WAIT, || fx.started_count() >= 1),
        "shared run did not start"
    );
    let row = wait_run(
        &fx,
        &id,
        |row| row["status"] == "running" && row["requests"].as_u64().unwrap_or(0) >= 10,
        WAIT,
    );
    assert_eq!(row["requests"], 10, "all ten requests should join: {row}");
    assert_eq!(
        fx.started_count(),
        1,
        "eligible overlap must share one start"
    );
    assert_eq!(fx.peak(), 1);

    fx.release("default");
    let mut outcomes = Vec::new();
    for proc in &mut procs {
        let out = proc.wait_output(WAIT);
        assert_eq!(
            out.code,
            Some(0),
            "shared client failed: {}",
            out.stderr_text()
        );
        assert_eq!(out.stdout, b"out-default\n");
        assert_eq!(out.stderr, b"err-default\n");
        outcomes.push(out);
    }
    assert!(outcomes.iter().all(|out| out.success()));

    let row = wait_run(
        &fx,
        &id,
        |row| row["status"] == "succeeded" && row["accepted"].as_u64().unwrap_or(0) >= 10,
        WAIT,
    );
    assert_eq!(row["requests"], 10);
    assert_eq!(row["accepted"], 10);
    assert_eq!(fx.started_count(), 1);

    let id_path_2 = fx.io_path("shared-id-2");
    let id_text_2 = id_path_2.to_string_lossy().into_owned();
    let options_2 = ["--id-file", id_text_2.as_str()];
    let mut next = fx.spawn_dedupe(&script, &options_2, &repo, &[], &[]);
    let out = next.wait_output(WAIT);
    assert_eq!(out.code, Some(0));
    assert_eq!(out.stdout, b"out-default\n");
    let second_id = wait_id_file(&id_path_2, SHORT);
    assert_ne!(
        second_id, id,
        "fresh request after completion must run again"
    );
    assert_eq!(
        fx.started_count(),
        2,
        "fresh request after completion starts again"
    );
    let row2 = wait_run(&fx, &second_id, |row| row["status"] == "succeeded", WAIT);
    assert_eq!(row2["requests"], 1);
    assert_eq!(row2["accepted"], 1);
}

#[test]
fn id_file_is_written_before_queued_run_completes() {
    let fx = Fixture::with_concurrency(1);
    let script = fx.barrier_script("block.sh");

    let mut blocker = fx.spawn_standalone(&script, &[], fx.work(), &[("VV_MARK", "block")], &[]);
    assert!(wait_until(WAIT, || fx.started_count() == 1));
    assert_eq!(fx.started_marks(), vec!["block".to_owned()]);

    let id_path = fx.io_path("queued-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut queued =
        fx.spawn_standalone(&script, &options, fx.work(), &[("VV_MARK", "queued")], &[]);
    let id = wait_id_file(&id_path, WAIT);
    let row = wait_run(&fx, &id, |row| row["status"] == "queued", WAIT);
    assert_eq!(row["requests"], 1);
    assert_eq!(row["status"], "queued");
    assert_eq!(
        fx.started_marks(),
        vec!["block".to_owned()],
        "queued command must not have started"
    );

    let status = status_json(&fx);
    let active = status["runs"].as_array().unwrap();
    assert!(
        active
            .iter()
            .any(|row| row["id"].as_str() == Some(&id) && row["status"] == "queued"),
        "status --json should include queued run: {status}"
    );

    let before = fs::read_to_string(&id_path).unwrap();
    let mtime_before = fs::metadata(&id_path).unwrap().modified().unwrap();
    thread::sleep(Duration::from_millis(120));
    assert_eq!(fs::read_to_string(&id_path).unwrap(), before);
    assert_eq!(
        fs::metadata(&id_path).unwrap().modified().unwrap(),
        mtime_before
    );

    fx.release("block");
    assert_eq!(blocker.wait_output(WAIT).code, Some(0));
    assert!(wait_until(WAIT, || fx.started_count() == 2));
    fx.release("queued");
    let out = queued.wait_output(WAIT);
    assert_eq!(out.code, Some(0));
    assert_eq!(out.stdout_text(), "out-queued\n");

    assert_eq!(fs::read_to_string(&id_path).unwrap(), before);
    assert_eq!(
        fs::metadata(&id_path).unwrap().modified().unwrap(),
        mtime_before
    );
    let row = wait_run(&fx, &id, |row| row["status"] == "succeeded", WAIT);
    assert_eq!(row["requests"], 1);
}

#[test]
fn status_and_runs_json_have_versioned_shape() {
    let fx = Fixture::new();
    let id_path = fx.io_path("simple-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let args = [
        "--id-file",
        id_text.as_str(),
        "--",
        "/bin/sh",
        "-c",
        "printf 'hello\\n'",
    ];
    let out = fx.run(&args, None, &[]);
    assert_eq!(out.code, Some(0), "{}", out.stderr_text());
    assert_eq!(out.stdout_text(), "hello\n");
    let id = wait_id_file(&id_path, SHORT);

    let value = json_value(&fx, &["runs", "--json"]);
    assert_eq!(value["version"], 1);
    let runs = value["runs"].as_array().expect("runs array");
    let row = runs
        .iter()
        .find(|row| row["id"].as_str() == Some(&id))
        .unwrap_or_else(|| panic!("completed run {id} missing from runs --json: {value}"));
    assert_eq!(row["status"], "succeeded");
    assert_eq!(row["requests"], 1);
    assert!(row["id"].is_string());
    assert!(row["accepted"].is_number());

    let status = status_json(&fx);
    assert!(
        !status["runs"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"].as_str() == Some(&id)),
        "completed run should not be active in status --json: {status}"
    );
}
