#[path = "support/mod.rs"]
mod support;

use std::fs;
use support::*;

fn write_pool_config(repo: &std::path::Path, text: &str) {
    fs::write(repo.join("vv-pool.toml"), text).expect("write vv-pool.toml");
}

fn commit_pool_config(fx: &Fixture, repo: &std::path::Path, text: &str) {
    write_pool_config(repo, text);
    fx.commit_all(repo, "add pool config");
}

#[test]
fn equal_worktrees_share_but_other_commits_and_clones_do_not() {
    let fx = Fixture::new();
    let repo = fx.init_repo("main");
    let script = fx.barrier_script("block.sh");
    let first_commit = fx.head(&repo);
    let wt_same = fx.worktree_add(&repo, "wt-same", &first_commit);

    let base = fx.started_count();
    let id_path = fx.io_path("wt-share-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let a = fx.spawn_dedupe(&script, &options, &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &wt_same, &[], &[]);
    let (out_a, out_b) = assert_shared_pair(&fx, &id_path, base, a, b);
    assert_eq!(out_a.code, Some(0), "{}", out_a.stderr_text());
    assert_eq!(out_b.code, Some(0), "{}", out_b.stderr_text());
    assert_eq!(out_a.stdout, b"out-default\n");
    assert_eq!(out_b.stdout, b"out-default\n");
    fx.unrelease();

    // Same tree, different HEAD commit: still not shareable.
    fx.git(&repo, &["commit", "--allow-empty", "-q", "-m", "same tree"]);
    let second_commit = fx.head(&repo);
    assert_ne!(first_commit, second_commit);
    let wt_diff = fx.worktree_add(&repo, "wt-diff", &first_commit);
    assert_eq!(
        fx.git(&repo, &["rev-parse", "HEAD^{tree}"]),
        fx.git(&wt_diff, &["rev-parse", "HEAD^{tree}"])
    );
    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &wt_diff, &[], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();

    // Independent clone without explicit project ID: default identity differs.
    let clone = fx.clone_repo(&repo, "clone-default");
    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &clone, &[], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
}

#[test]
fn explicit_project_id_shared_across_clones_and_ids_differ() {
    let fx = Fixture::new();
    let repo = fx.init_repo("id-main");
    fs::write(repo.join(".gitignore"), "ignored.txt\nvv-pool.toml\n").unwrap();
    fx.commit_all(&repo, "ignore local pool config");
    let clone1 = fx.clone_repo(&repo, "id-clone-1");
    let clone2 = fx.clone_repo(&repo, "id-clone-2");
    let script = fx.barrier_script("block.sh");

    write_pool_config(&clone1, "[project]\nid = \"shared-project\"\n");
    write_pool_config(&clone2, "[project]\nid = \"shared-project\"\n");
    let base = fx.started_count();
    let id_path = fx.io_path("clone-share-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let a = fx.spawn_dedupe(&script, &options, &clone1, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &clone2, &[], &[]);
    let (out_a, out_b) = assert_shared_pair(&fx, &id_path, base, a, b);
    assert_eq!(out_a.code, Some(0), "{}", out_a.stderr_text());
    assert_eq!(out_b.code, Some(0), "{}", out_b.stderr_text());
    fx.unrelease();

    write_pool_config(&clone2, "[project]\nid = \"other-project\"\n");
    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &clone1, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &clone2, &[], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
}

#[test]
fn repository_relative_cwd_is_part_of_identity() {
    let fx = Fixture::new();
    let repo = fx.init_repo("cwd-repo");
    fs::create_dir_all(repo.join("a")).unwrap();
    fs::create_dir_all(repo.join("b")).unwrap();
    fs::write(repo.join("a/keep.txt"), "a\n").unwrap();
    fs::write(repo.join("b/keep.txt"), "b\n").unwrap();
    fx.commit_all(&repo, "add subdirs");
    let script = fx.barrier_script("block.sh");

    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo.join("a"), &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo.join("b"), &[], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
}

#[test]
fn argv_boundaries_are_part_of_identity() {
    let fx = Fixture::new();
    let repo = fx.init_repo("argv-repo");
    let script = fx.barrier_script("block.sh");

    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo, &[], &["a b"]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[], &["a", "b"]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
}

#[test]
fn declared_environment_values_absent_and_empty_are_distinct() {
    let fx = Fixture::new();
    let repo = fx.init_repo("env-repo");
    commit_pool_config(&fx, &repo, "[dedupe]\nenv = [\"VV_POOL_INPUT\"]\n");
    let script = fx.barrier_script("block.sh");

    // Undeclared environment variables are not part of the declared identity.
    let base = fx.started_count();
    let id_path = fx.io_path("env-share-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let a = fx.spawn_dedupe(
        &script,
        &options,
        &repo,
        &[("VV_POOL_UNDECLARED", "one")],
        &[],
    );
    let b = fx.spawn_dedupe(&script, &[], &repo, &[("VV_POOL_UNDECLARED", "two")], &[]);
    let (out_a, out_b) = assert_shared_pair(&fx, &id_path, base, a, b);
    assert_eq!(out_a.code, Some(0), "{}", out_a.stderr_text());
    assert_eq!(out_b.code, Some(0), "{}", out_b.stderr_text());
    fx.unrelease();

    // Absent differs from empty for a declared variable.
    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[("VV_POOL_INPUT", "")], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();

    // Different nonempty values differ too.
    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo, &[("VV_POOL_INPUT", "alpha")], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[("VV_POOL_INPUT", "beta")], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
}

#[test]
fn user_key_salt_scopes_dedupe_without_replacing_builtin_checks() {
    let fx = Fixture::new();
    let repo = fx.init_repo("key-repo");
    commit_pool_config(&fx, &repo, "[dedupe]\nenv = [\"VV_POOL_INPUT\"]\n");
    let script = fx.barrier_script("block.sh");

    let base = fx.started_count();
    let id_path = fx.io_path("key-share-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let first_options = ["--id-file", id_text.as_str(), "--key", "same"];
    let second_options = ["--key", "same"];
    let a = fx.spawn_dedupe(
        &script,
        &first_options,
        &repo,
        &[("VV_POOL_INPUT", "alpha")],
        &[],
    );
    let b = fx.spawn_dedupe(
        &script,
        &second_options,
        &repo,
        &[("VV_POOL_INPUT", "alpha")],
        &[],
    );
    let (out_a, out_b) = assert_shared_pair(&fx, &id_path, base, a, b);
    assert_eq!(out_a.code, Some(0), "{}", out_a.stderr_text());
    assert_eq!(out_b.code, Some(0), "{}", out_b.stderr_text());
    fx.unrelease();

    // Same user key must not override the declared environment check.
    let base = fx.started_count();
    let a = fx.spawn_dedupe(
        &script,
        &["--key", "same"],
        &repo,
        &[("VV_POOL_INPUT", "alpha")],
        &[],
    );
    let b = fx.spawn_dedupe(
        &script,
        &["--key", "same"],
        &repo,
        &[("VV_POOL_INPUT", "beta")],
        &[],
    );
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();

    // Different user keys do not share even with identical inputs.
    let base = fx.started_count();
    let a = fx.spawn_dedupe(
        &script,
        &["--key", "one"],
        &repo,
        &[("VV_POOL_INPUT", "alpha")],
        &[],
    );
    let b = fx.spawn_dedupe(
        &script,
        &["--key", "two"],
        &repo,
        &[("VV_POOL_INPUT", "alpha")],
        &[],
    );
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
}

#[test]
fn clean_ignored_share_while_dirty_index_tracked_and_untracked_run_standalone() {
    let fx = Fixture::new();
    let repo = fx.init_repo("dirty-repo");
    let script = fx.barrier_script("block.sh");

    // Ignored files do not affect eligibility.
    fs::write(repo.join("ignored.txt"), "ignored\n").unwrap();
    let base = fx.started_count();
    let id_path = fx.io_path("ignored-share-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let a = fx.spawn_dedupe(&script, &options, &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let (out_a, out_b) = assert_shared_pair(&fx, &id_path, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();

    // Tracked modification (unstaged) forces standalone.
    fs::write(repo.join("tracked.txt"), "edited\n").unwrap();
    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
    fx.git(&repo, &["checkout", "--", "tracked.txt"]);

    // Dirty index (staged edit) forces standalone.
    fs::write(repo.join("tracked.txt"), "staged\n").unwrap();
    fx.git(&repo, &["add", "tracked.txt"]);
    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
    fx.git(&repo, &["reset", "--hard", "-q"]);

    // Nonignored untracked content forces standalone.
    fs::write(repo.join("untracked.txt"), "new\n").unwrap();
    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
    fs::remove_file(repo.join("untracked.txt")).unwrap();

    // Back to clean (only ignored content): sharing works again.
    let base = fx.started_count();
    let id_path = fx.io_path("clean-again-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let a = fx.spawn_dedupe(&script, &options, &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let (out_a, out_b) = assert_shared_pair(&fx, &id_path, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
}

#[test]
fn hidden_index_entries_run_standalone() {
    let fx = Fixture::new();
    let repo = fx.init_repo("hidden-repo");
    let script = fx.barrier_script("block.sh");
    fx.git(
        &repo,
        &["update-index", "--assume-unchanged", "tracked.txt"],
    );

    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();

    fx.git(
        &repo,
        &["update-index", "--no-assume-unchanged", "tracked.txt"],
    );
    let base = fx.started_count();
    let id_path = fx.io_path("hidden-restored-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let a = fx.spawn_dedupe(&script, &options, &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let (out_a, out_b) = assert_shared_pair(&fx, &id_path, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
}

#[test]
fn sparse_checkout_runs_standalone() {
    let fx = Fixture::new();
    let repo = fx.init_repo("sparse-repo");
    fs::write(repo.join("extra.txt"), "extra\n").unwrap();
    fx.commit_all(&repo, "add extra");
    fx.git(&repo, &["config", "core.sparseCheckout", "true"]);
    fs::write(repo.join(".git/info/sparse-checkout"), "/tracked.txt\n").unwrap();
    fx.git(&repo, &["read-tree", "-mu", "HEAD"]);
    assert!(
        !repo.join("extra.txt").exists(),
        "sparse checkout should hide extra.txt"
    );
    assert!(repo.join("tracked.txt").exists());
    let script = fx.barrier_script("block.sh");

    let base = fx.started_count();
    let a = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let b = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let (out_a, out_b) = assert_no_share_pair(&fx, base, a, b);
    assert_eq!(out_a.code, Some(0));
    assert_eq!(out_b.code, Some(0));
    fx.unrelease();
}

#[test]
fn changed_queued_source_fails_stale_without_starting_command() {
    let fx = Fixture::with_concurrency(1);
    let repo = fx.init_repo("queued-source");
    let script = fx.barrier_script("block.sh");

    let mut blocker = fx.spawn_standalone(&script, &[], fx.work(), &[("VV_MARK", "block")], &[]);
    assert!(wait_until(WAIT, || fx.started_count() == 1));

    let id_path = fx.io_path("queued-source-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];
    let mut queued = fx.spawn_dedupe(&script, &options, &repo, &[], &[]);
    let id = wait_id_file(&id_path, WAIT);
    wait_run(&fx, &id, |row| row["status"] == "queued", WAIT);

    fs::write(repo.join("tracked.txt"), "changed while queued\n").unwrap();
    fx.release("block");
    fx.release("default");
    assert_eq!(blocker.wait_output(WAIT).code, Some(0));

    let out = queued.wait_output(WAIT);
    assert!(
        !out.success(),
        "stale queued request must fail: {out:?}",
        out = out.stderr_text()
    );
    assert_eq!(out.code, Some(125));
    assert!(
        out.stderr_text().to_ascii_lowercase().contains("stale"),
        "expected stale diagnostic, got: {}",
        out.stderr_text()
    );
    assert_eq!(
        fx.started_marks(),
        vec!["block".to_owned()],
        "stale queued run must not start its command"
    );
    let row = wait_run(&fx, &id, |row| row["status"] == "stale", WAIT);
    assert_eq!(row["code"], 125);
    assert_eq!(row["accepted"], 0);
}

#[test]
fn changed_running_source_invalidates_result_for_every_requester() {
    let fx = Fixture::new();
    let repo = fx.init_repo("running-source");
    let script = fx.barrier_script("block.sh");
    let id_path = fx.io_path("running-source-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];

    let mut a = fx.spawn_dedupe(&script, &options, &repo, &[], &[]);
    let mut b = fx.spawn_dedupe(&script, &[], &repo, &[], &[]);
    let id = wait_id_file(&id_path, WAIT);
    wait_run(
        &fx,
        &id,
        |row| row["status"] == "running" && row["requests"].as_u64().unwrap_or(0) >= 2,
        WAIT,
    );
    assert!(wait_until(WAIT, || fx.started_count() == 1));

    fs::write(repo.join("tracked.txt"), "changed while running\n").unwrap();
    fx.release("default");
    let out_a = a.wait_output(WAIT);
    let out_b = b.wait_output(WAIT);
    for out in [&out_a, &out_b] {
        assert!(!out.success(), "changed source must not report success");
        assert_eq!(out.code, Some(125));
        assert!(
            out.stderr_text().to_ascii_lowercase().contains("stale"),
            "expected stale diagnostic, got: {}",
            out.stderr_text()
        );
    }
    let row = wait_run(&fx, &id, |row| row["status"] == "stale", WAIT);
    assert_eq!(row["code"], 125);
    assert_eq!(row["accepted"], 0);
    assert_eq!(fx.started_count(), 1);
}

#[test]
fn changed_follower_is_stale_while_stable_source_succeeds() {
    let fx = Fixture::new();
    let repo = fx.init_repo("follower-source");
    let head = fx.head(&repo);
    let follower = fx.worktree_add(&repo, "follower", &head);
    let script = fx.barrier_script("block.sh");
    let id_path = fx.io_path("follower-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];

    let mut source = fx.spawn_dedupe(&script, &options, &repo, &[], &[]);
    let id = wait_id_file(&id_path, WAIT);
    wait_run(&fx, &id, |row| row["status"] == "running", WAIT);
    assert!(wait_until(WAIT, || fx.started_count() == 1));
    let mut follow = fx.spawn_dedupe(&script, &[], &follower, &[], &[]);
    wait_run(
        &fx,
        &id,
        |row| row["status"] == "running" && row["requests"].as_u64().unwrap_or(0) >= 2,
        WAIT,
    );

    fs::write(follower.join("tracked.txt"), "changed follower\n").unwrap();
    fx.release("default");
    let source_out = source.wait_output(WAIT);
    let follow_out = follow.wait_output(WAIT);
    assert_eq!(source_out.code, Some(0), "{}", source_out.stderr_text());
    assert_eq!(source_out.stdout, b"out-default\n");
    assert!(!follow_out.success(), "changed follower must fail");
    assert_eq!(follow_out.code, Some(125));
    assert!(
        follow_out
            .stderr_text()
            .to_ascii_lowercase()
            .contains("stale"),
        "expected stale diagnostic, got: {}",
        follow_out.stderr_text()
    );
    assert_eq!(fx.started_count(), 1);
    let row = wait_run(
        &fx,
        &id,
        |row| row["status"] == "succeeded" && row["accepted"].as_u64() == Some(1),
        WAIT,
    );
    assert_eq!(row["requests"], 2);
    assert_eq!(row["accepted"], 1);
}

#[test]
fn change_and_revert_between_checks_is_invisible_by_contract() {
    let fx = Fixture::new();
    let repo = fx.init_repo("revert-repo");
    let script = fx.barrier_script("block.sh");
    let id_path = fx.io_path("revert-id");
    let id_text = id_path.to_string_lossy().into_owned();
    let options = ["--id-file", id_text.as_str()];

    let mut client = fx.spawn_dedupe(&script, &options, &repo, &[], &[]);
    let id = wait_id_file(&id_path, WAIT);
    wait_run(&fx, &id, |row| row["status"] == "running", WAIT);
    assert!(wait_until(WAIT, || fx.started_count() == 1));

    // A transient change that is reverted before the finish validation is
    // invisible to snapshot-free checks; strict evidence needs immutable inputs.
    fs::write(repo.join("tracked.txt"), "transient\n").unwrap();
    fs::write(repo.join("tracked.txt"), "one\n").unwrap();
    assert_eq!(fx.git(&repo, &["status", "--porcelain"]), "");

    fx.release("default");
    let out = client.wait_output(WAIT);
    assert_eq!(out.code, Some(0), "{}", out.stderr_text());
    assert_eq!(out.stdout, b"out-default\n");
    let row = wait_run(
        &fx,
        &id,
        |row| row["status"] == "succeeded" && row["accepted"].as_u64() == Some(1),
        WAIT,
    );
    assert_eq!(row["requests"], 1);
}
