mod support;

use std::{fs, path::Path};
use support::*;

// Keep the physical-start counter outside the checkout and the pool.
const CHECK: &str = r#"
test -z "${VV_POOL_FORCE+x}${VV_POOL_NO_CACHE+x}${VV_POOL_VERBOSE+x}" || exit 99
echo start >> "$STARTS"
printf 'out\000\377\n'
printf 'err\200\n' >&2
exit "${RESULT:-0}"
"#;

fn check(fx: &Fixture, repo: &Path, options: &[&str], env: &[(&str, &str)]) -> CmdOutput {
    let path = fx.io_path("starts");
    let mut vars = env.to_vec();
    vars.push(("STARTS", path.to_str().unwrap()));
    let mut args = vec!["--dedupe"];
    args.extend_from_slice(options);
    args.extend(["--", "/bin/sh", "-c", CHECK]);
    fx.run(&args, Some(repo), &vars)
}

fn starts(fx: &Fixture) -> usize {
    fs::read_to_string(fx.io_path("starts"))
        .unwrap()
        .lines()
        .count()
}

#[test]
fn success_replays_both_streams_and_the_same_id_across_worktrees_after_restart() {
    let fx = Fixture::new();
    let repo = fx.init_repo("source");
    let other = fx.worktree_add(&repo, "other", "HEAD");
    let mut coordinator = fx.spawn(&["__coordinate"], Some(fx.home()), &[]);
    assert!(wait_until(SHORT, || fx
        .home()
        .join("control.sock")
        .exists()));
    let path = fx.io_path("id");
    let opts = ["--cache", "30m", "--id-file", path.to_str().unwrap()];
    let first = check(&fx, &repo, &opts, &[]);
    assert_eq!(first.code, Some(0), "{}", first.stderr_text());
    assert_eq!(first.stdout, b"out\0\xff\n");
    assert_eq!(first.stderr, b"err\x80\n");
    let id = wait_id_file(&path, SHORT);
    let journal = fx.home().join("runs").join(&id).join("journal");
    let before = fs::read(&journal).unwrap();
    fs::remove_file(&path).unwrap();
    coordinator.kill();
    let cached = check(&fx, &other, &opts, &[]);
    assert_eq!(cached.code, first.code);
    assert_eq!(cached.stdout, first.stdout);
    assert_eq!(cached.stderr, first.stderr);
    assert_eq!(wait_id_file(&path, SHORT), id);
    assert_eq!(fs::read(journal).unwrap(), before);
    assert_eq!(starts(&fx), 1);
    let stats = json_value(&fx, &["stats", "--json"]);
    for (name, value) in [
        ("runs", 1),
        ("requests", 2),
        ("joined", 1),
        ("cache_hits", 1),
        ("avoided_runs", 1),
    ] {
        assert_eq!(stats[name], value, "{stats}");
    }
    let detail = json_value(&fx, &["inspect", &id, "--json"]);
    assert_eq!(detail["cache_hits"], 1);
    assert_eq!(detail["accepted"], 2);
}

#[test]
fn bypass_refreshes_and_failure_never_resurrects_an_older_success() {
    let fx = Fixture::new();
    let repo = fx.init_repo("checkout");
    let path = fx.io_path("latest-id");
    let opts = ["--cache", "1h", "--id-file", path.to_str().unwrap()];
    assert!(check(&fx, &repo, &opts, &[]).success());
    let hit = check(&fx, &repo, &opts, &[("VV_POOL_VERBOSE", "1")]);
    assert!(hit.stderr_text().contains("cache-hit"));
    assert_eq!(starts(&fx), 1);
    let bad = check(
        &fx,
        &repo,
        &opts,
        &[("VV_POOL_FORCE", "1"), ("RESULT", "7")],
    );
    assert_eq!(bad.code, Some(7));
    assert_eq!(check(&fx, &repo, &opts, &[("RESULT", "8")]).code, Some(8));
    assert!(check(&fx, &repo, &opts, &[]).success());
    assert_eq!(starts(&fx), 4);
    let previous = wait_id_file(&path, SHORT);
    assert!(check(&fx, &repo, &opts, &[("VV_POOL_NO_CACHE", "1")]).success());
    let refreshed = wait_id_file(&path, SHORT);
    assert_ne!(previous, refreshed);
    fs::remove_file(&path).unwrap();
    assert!(check(&fx, &repo, &opts, &[]).success());
    assert_eq!(refreshed, wait_id_file(&path, SHORT));
    assert_eq!(starts(&fx), 5);
    assert!(check(&fx, &repo, &[], &[]).success());
    assert!(check(&fx, &repo, &opts, &[]).success());
    assert_eq!(
        starts(&fx),
        7,
        "live-only checks neither read nor seed completed results"
    );
}

#[test]
fn force_is_a_new_fifo_attempt_and_no_cache_can_still_join_it() {
    let fx = Fixture::with_concurrency(1);
    let repo = fx.init_repo("checkout");
    let script = fx.barrier_script("live.sh");
    let start = |name: &str, flag: &str| {
        let file = fx.io_path(name);
        let mut opts = vec![
            "--cache",
            "10m",
            "--id-file",
            file.to_str().unwrap(),
            "--verbose",
        ];
        if !flag.is_empty() {
            opts.push(flag);
        }
        let child = fx.spawn_dedupe(&script, &opts, &repo, &[("VV_MARK", name)], &[]);
        (child, wait_id_file(&file, WAIT))
    };
    let (mut a, id_a) = start("a", "");
    assert!(wait_until(WAIT, || fx.started_count() == 1));
    let (mut b, id_b) = start("b", "--force");
    assert_ne!(id_a, id_b);
    let (mut c, id_c) = start("c", "--no-cache");
    assert_eq!(id_b, id_c);
    assert_eq!(find_run(&fx, &id_b).unwrap()["status"], "queued");
    fx.release("a");
    assert!(a.wait_output(WAIT).success());
    assert!(wait_until(WAIT, || fx.started_count() == 2));
    fx.release("b");
    let fresh = b.wait_output(WAIT);
    let joined = c.wait_output(WAIT);
    assert!(fresh.success() && joined.success());
    assert!(fresh.stderr_text().contains("vv-pool: new "));
    assert!(joined.stderr_text().contains("vv-pool: joined "));
    assert_eq!(joined.stdout, b"out-b\n");
    let (mut d, id_d) = start("d", "");
    assert_eq!(id_d, id_b);
    assert!(
        d.wait_output(WAIT)
            .stderr_text()
            .contains("vv-pool: cache-hit ")
    );
    assert_eq!(fx.started_marks(), ["a", "b"]);
}

#[test]
fn newer_failure_wins_even_if_older_success_finishes_last() {
    let fx = Fixture::new();
    let repo = fx.init_repo("checkout");
    let script = fx.barrier_script("overlap.sh");
    let mut a = fx.spawn_dedupe(
        &script,
        &["--cache", "30m"],
        &repo,
        &[("VV_MARK", "a")],
        &[],
    );
    assert!(wait_until(WAIT, || fx.started_count() == 1));
    fx.release("b");
    let mut b = fx.spawn_dedupe(
        &script,
        &["--cache", "30m"],
        &repo,
        &[("VV_POOL_FORCE", "1"), ("VV_MARK", "b"), ("VV_CODE", "23")],
        &[],
    );
    assert_eq!(b.wait_output(WAIT).code, Some(23));
    fx.release("a");
    assert!(a.wait_output(WAIT).success());
    fx.release("c");
    let mut c = fx.spawn_dedupe(
        &script,
        &["--cache", "30m"],
        &repo,
        &[("VV_MARK", "c")],
        &[],
    );
    assert_eq!(c.wait_output(WAIT).stdout, b"out-c\n");
    assert_eq!(fx.started_marks(), ["a", "b", "c"]);
}

#[test]
fn missing_or_damaged_output_and_dirty_or_different_inputs_are_misses() {
    let fx = Fixture::new();
    let repo = fx.init_repo("checkout");
    let path = fx.io_path("id");
    let opts = ["--cache", "30m", "--id-file", path.to_str().unwrap()];
    for damage in ["delete", "short", "extra", "bad-tag"] {
        let first = check(&fx, &repo, &opts, &[]);
        assert!(first.success());
        let id = wait_id_file(&path, SHORT);
        let journal = fx.home().join("runs").join(&id).join("journal");
        let mut bytes = fs::read(&journal).unwrap();
        match damage {
            "delete" => fs::remove_file(journal).unwrap(),
            "short" => fs::write(journal, &bytes[..bytes.len() - 1]).unwrap(),
            "extra" => {
                bytes.push(1);
                fs::write(journal, bytes).unwrap()
            }
            _ => {
                bytes[0] = 7;
                fs::write(journal, bytes).unwrap()
            }
        }
        let next = check(&fx, &repo, &opts, &[]);
        assert!(next.success());
        assert_ne!(wait_id_file(&path, SHORT), id);
        assert_eq!((next.stdout, next.stderr), (first.stdout, first.stderr));
    }
    assert_eq!(starts(&fx), 5);
    fs::write(repo.join("new"), "untracked").unwrap();
    for _ in 0..2 {
        assert!(check(&fx, &repo, &opts, &[]).success());
    }
    fs::remove_file(repo.join("new")).unwrap();
    assert!(check(&fx, &repo, &["--cache", "30m", "--key", "other"], &[]).success());
    assert_eq!(starts(&fx), 8);
}

#[test]
fn cancelled_or_stale_refresh_supersedes_a_cached_pass() {
    for reason in ["cancelled", "stale"] {
        let fx = Fixture::new();
        let repo = fx.init_repo("invalidate");
        let script = fx.barrier_script("hold.sh");
        let path = fx.io_path("id");
        let opts = ["--cache", "30m", "--id-file", path.to_str().unwrap()];
        let start = |mark: &str, force: &str| {
            fx.spawn_dedupe(
                &script,
                &opts,
                &repo,
                &[("VV_MARK", mark), ("VV_POOL_FORCE", force)],
                &[],
            )
        };
        fx.release("original");
        assert!(start("original", "0").wait_output(WAIT).success());
        assert!(start("cached", "0").wait_output(WAIT).success());
        assert_eq!(fx.started_count(), 1);
        let original = wait_id_file(&path, SHORT);
        fs::remove_file(&path).unwrap();
        let mut refresh = start("refresh", "1");
        assert!(wait_until(WAIT, || fx.started_count() == 2));
        let id = wait_id_file(&path, SHORT);
        assert_ne!(id, original);
        if reason == "cancelled" {
            assert!(fx.run(&["cancel", &id], None, &[]).success());
        } else {
            fs::write(repo.join("extra"), "change").unwrap();
            fx.release("refresh");
        }
        assert!(!refresh.wait_output(WAIT).success());
        assert_eq!(find_run(&fx, &id).unwrap()["status"], reason);
        if reason == "stale" {
            fs::remove_file(repo.join("extra")).unwrap();
        }
        fx.release("after");
        assert_eq!(start("after", "0").wait_output(WAIT).stdout, b"out-after\n");
        assert_eq!(fx.started_marks(), ["original", "refresh", "after"]);
    }
}

#[test]
fn invalid_cache_options_never_start_work() {
    let fx = Fixture::new();
    for ttl in ["0s", "3", "10ms", "-1h", "18446744073709551615d"] {
        assert_eq!(
            fx.run(&["--dedupe", "--cache", ttl, "--", "true"], None, &[])
                .code,
            Some(2)
        );
    }
    assert_eq!(
        fx.run(&["--cache", "1h", "--", "true"], None, &[]).code,
        Some(2)
    );
    assert!(runs_list(&fx).is_empty());
}

// Simulate elapsed time on the same recorded run without changing the clock.
fn age(fx: &Fixture, id: &str, include_end: bool) {
    let dir = fx.home().join("runs").join(id);
    for (name, field) in [("run.json", "started_ms"), ("result.json", "ended_ms")] {
        if name == "result.json" && !include_end {
            break;
        }
        let path = dir.join(name);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value[field] = (value[field].as_u64().unwrap() - 120_000).into();
        if name == "run.json" {
            value["created_ms"] = (value["created_ms"].as_u64().unwrap() - 120_000).into();
        }
        fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
    }
}

#[test]
fn joining_cannot_enable_or_extend_the_creators_cache_policy() {
    for producer in [&[][..], &["--cache", "1m"][..]] {
        let fx = Fixture::new();
        let repo = fx.init_repo("policy");
        let script = fx.barrier_script("live.sh");
        let mut a = fx.spawn_dedupe(&script, producer, &repo, &[], &[]);
        assert!(wait_until(WAIT, || fx.started_count() == 1));
        let path = fx.io_path("id");
        let opts = ["--cache", "1h", "--id-file", path.to_str().unwrap()];
        let mut b = fx.spawn_dedupe(&script, &opts, &repo, &[], &[]);
        let id = wait_id_file(&path, WAIT);
        wait_run(&fx, &id, |row| row["requests"] == 2, WAIT);
        fx.release("default");
        assert!(a.wait_output(WAIT).success() && b.wait_output(WAIT).success());
        assert_eq!(fx.started_count(), 1);
        if !producer.is_empty() {
            age(&fx, &id, true);
        }
        let mut next = fx.spawn_dedupe(&script, &opts, &repo, &[], &[]);
        assert!(next.wait_output(WAIT).success());
        assert_ne!(id, wait_id_file(&path, SHORT));
        assert_eq!(fx.started_count(), 2);
    }
}

#[test]
fn shorter_ttl_wins_in_both_directions_and_hits_do_not_renew_it() {
    let fx = Fixture::new();
    let repo = fx.init_repo("ttl");
    let file = fx.io_path("id");
    let run = |ttl: &str| {
        let out = check(
            &fx,
            &repo,
            &["--cache", ttl, "--id-file", file.to_str().unwrap()],
            &[],
        );
        assert!(out.success(), "{}", out.stderr_text());
        wait_id_file(&file, SHORT)
    };
    let first = run("1d");
    age(&fx, &first, false);
    assert_eq!(first, run("1m"), "TTL must start at completion");
    age(&fx, &first, true);
    assert_eq!(first, run("1h"));
    let short = run("1m");
    assert_ne!(first, short);
    age(&fx, &short, true);
    assert_ne!(short, run("1h"));
    assert_eq!(starts(&fx), 3);
}

#[test]
fn empty_output_is_reusable_without_a_slot_but_a_missing_empty_journal_is_not() {
    let fx = Fixture::with_concurrency(1);
    let repo = fx.init_repo("silent");
    let file = fx.io_path("id");
    let args = [
        "--dedupe",
        "--cache",
        "30m",
        "--id-file",
        file.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        "echo start >> \"$VV_POOL_HOME/physical\"",
    ];
    let first = fx.run(&args, Some(&repo), &[]);
    let id = wait_id_file(&file, SHORT);
    assert!(first.success() && first.stdout.is_empty() && first.stderr.is_empty());
    let script = fx.barrier_script("busy.sh");
    let mut blocker = fx.spawn_standalone(&script, &[], fx.work(), &[], &[]);
    assert!(wait_until(WAIT, || fx.started_count() == 1));
    let cached = fx.run(&args, Some(&repo), &[]);
    assert!(cached.success() && blocker.is_running());
    assert_eq!(id, wait_id_file(&file, SHORT));
    fx.release("default");
    assert!(blocker.wait_output(WAIT).success());
    fs::remove_file(fx.home().join("runs").join(&id).join("journal")).unwrap();
    assert!(fx.run(&args, Some(&repo), &[]).success());
    assert_ne!(id, wait_id_file(&file, SHORT));
    assert_eq!(
        fs::read_to_string(fx.home().join("physical")).unwrap(),
        "start\nstart\n"
    );
}
