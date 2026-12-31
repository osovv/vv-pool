mod support;

use serde_json::Value;
use std::{fs, os::unix::fs::PermissionsExt, path::Path, process::Command};
use support::*;

// Use a short temporary HOME even on macOS, where the socket path is limited.
fn sandbox() -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix("vp")
        .tempdir_in("/tmp")
        .unwrap()
}

// Tear down the real discovery root before removing the temporary HOME.
struct ProfileHome<'a>(&'a Fixture, tempfile::TempDir);

impl Drop for ProfileHome<'_> {
    fn drop(&mut self) {
        self.0
            .cleanup_pool(&self.1.path().join(".local/share/vv-pool"));
    }
}

fn client(fx: &Fixture, home: &Path, profile: &str) -> Command {
    let mut cmd = fx.command::<&str>(&[]);
    cmd.env_remove("VV_POOL_HOME").env("HOME", home);
    for kind in ["CONFIG", "DATA", "CACHE", "STATE"] {
        cmd.env(format!("XDG_{kind}_HOME"), home.join(profile).join(kind));
    }
    cmd
}

fn json(fx: &Fixture, mut cmd: Command) -> Value {
    cmd.arg("--json");
    let out = fx.capture(cmd, None).wait_output(WAIT);
    assert!(out.success(), "{}", out.stderr_text());
    serde_json::from_slice(&out.stdout).unwrap()
}

fn config(home: &Path, limit: usize) {
    let dir = home.join(".config/vv-pool");
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("config.toml"),
        format!("[pool]\nconcurrency={limit}\n"),
    )
    .unwrap();
}

#[test]
fn paths_cannot_report_ambiguous_non_utf8_roots() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let tmp = sandbox();
    for suffix in [0xfe, 0xff] {
        let root = tmp.path().join(OsStr::from_bytes(&[suffix]));
        for variable in ["HOME", "VV_POOL_HOME"] {
            for args in [&["paths", "--json"][..], &["paths"][..]] {
                let out = Command::new(BIN)
                    .env_clear()
                    .env(variable, &root)
                    .args(args)
                    .output()
                    .unwrap();
                assert_eq!(out.status.code(), Some(125), "{out:?}");
                assert!(out.stdout.is_empty());
                assert!(String::from_utf8_lossy(&out.stderr).contains("UTF-8"));
            }
        }
    }
}

#[test]
fn paths_is_read_only_and_invalid_roots_never_fall_back() {
    let tmp = sandbox();
    let home = tmp.path().join("uncreated");
    let isolated = tmp.path().join("isolated");
    let mut cmd = Command::new(BIN);
    cmd.env_clear()
        .current_dir(tmp.path())
        .env("HOME", &home)
        .env("XDG_DATA_HOME", tmp.path().join("ambient"))
        .args(["paths", "--json"]);
    let out = cmd.output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let paths: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(paths["version"], 1);
    assert_eq!(paths["mode"], "default");
    assert_eq!(
        paths["config"],
        home.join(".config/vv-pool/config.toml").to_str().unwrap()
    );
    assert_eq!(
        paths["data"],
        home.join(".local/share/vv-pool").to_str().unwrap()
    );
    assert_eq!(
        paths["cache"],
        home.join(".cache/vv-pool").to_str().unwrap()
    );
    assert_eq!(
        paths["socket"],
        home.join(".local/share/vv-pool/control.sock")
            .to_str()
            .unwrap()
    );
    let out = cmd
        .env_remove("HOME")
        .env("VV_POOL_HOME", &isolated)
        .output()
        .unwrap();
    let paths: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(paths["mode"], "override");
    assert_eq!(paths["data"], isolated.to_str().unwrap());
    assert_eq!(paths["cache"], paths["data"]);
    assert_eq!(
        paths["config"],
        isolated.join("config.toml").to_str().unwrap()
    );
    for (name, value) in [
        ("HOME", ""),
        ("HOME", "relative"),
        ("VV_POOL_HOME", ""),
        ("VV_POOL_HOME", "relative"),
    ] {
        let out = Command::new(BIN)
            .env_clear()
            .current_dir(tmp.path())
            .env("HOME", &home)
            .env("XDG_DATA_HOME", tmp.path().join("ambient"))
            .env(name, value)
            .arg("status")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(125), "{out:?}");
    }
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    let missing = Command::new(BIN)
        .env_clear()
        .current_dir(tmp.path())
        .arg("paths")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(125));
    fs::create_dir(&isolated).unwrap();
    fs::set_permissions(&isolated, fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(BIN)
        .env_clear()
        .env("HOME", &home)
        .env("VV_POOL_HOME", &isolated)
        .arg("status")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(125));
    assert!(!home.exists());
}

#[test]
fn callers_with_distinct_xdg_roots_observe_one_fifo_and_preserve_child_environment() {
    let fx = Fixture::new();
    let tmp = ProfileHome(&fx, sandbox());
    let home = tmp.1.path();
    config(home, 2);
    let a = fx.init_repo("left");
    let b = fx.worktree_add(&a, "right", "HEAD");
    let script = fx.barrier_script("hold.sh");
    let mut children = Vec::new();
    for i in 0..10 {
        let profile = format!("app-{i}");
        let path = fx.io_path(&profile);
        let mut cmd = client(&fx, home, &profile);
        let show_env = r#"printf '%s\n' "$XDG_CONFIG_HOME" "$XDG_DATA_HOME" "$XDG_CACHE_HOME" "$XDG_STATE_HOME"
exec /bin/sh "$1""#;
        cmd.current_dir(if i % 2 == 0 { &a } else { &b })
            .env("VV_MARK", &profile)
            .arg("--id-file")
            .arg(&path)
            .args(["--", "/bin/sh", "-c", show_env, "sh", &script]);
        let child = fx.capture(cmd, None);
        wait_id_file(&path, WAIT);
        children.push((profile, child));
    }
    let mut observer = client(&fx, home, "observer");
    observer.arg("status");
    let status = json(&fx, observer);
    let rows = status["runs"].as_array().unwrap();
    assert_eq!(rows.len(), 10);
    assert_eq!(rows.iter().filter(|r| r["status"] == "running").count(), 2);
    assert!(wait_until(WAIT, || fx.started_count() >= 2));
    for (i, (profile, mut child)) in children.into_iter().enumerate() {
        assert!(wait_until(WAIT, || fx.started_count() >= (i + 2).min(10)));
        assert_eq!(fx.peak(), 2);
        fx.release(&profile);
        let out = child.wait_output(WAIT);
        assert!(out.success(), "{}", out.stderr_text());
        let mut expected = String::new();
        for kind in ["CONFIG", "DATA", "CACHE", "STATE"] {
            expected.push_str(&format!("{}/{profile}/{kind}\n", home.display()));
        }
        assert_eq!(out.stdout_text(), format!("{expected}out-{profile}\n"));
        assert!(!home.join(&profile).join("DATA/vv-pool").exists());
    }
    assert_eq!(fx.started_count(), 10);
    assert_eq!(fx.peak(), 2);
}

#[test]
fn worktrees_share_live_checks_history_and_cache_but_not_explicit_pools() {
    for profiles in [["a", "b"], ["b", "a"]] {
        let fx = Fixture::new();
        let tmp = ProfileHome(&fx, sandbox());
        let home = tmp.1.path();
        config(home, 1);
        let left = fx.init_repo("left");
        let right = fx.worktree_add(&left, "right", "HEAD");
        let script = fx.barrier_script("hold.sh");
        let run = |profile: &str, repo: &Path, name: &str, isolated: bool| {
            let file = fx.io_path(name);
            let mut cmd = client(&fx, home, profile);
            if isolated {
                cmd.env("VV_POOL_HOME", fx.home());
            }
            cmd.current_dir(repo)
                .env("VV_MARK", name)
                .arg("--id-file")
                .arg(&file)
                .args(["--dedupe", "--cache", "30m", "--", "/bin/sh", &script]);
            let child = fx.capture(cmd, None);
            (child, wait_id_file(&file, WAIT))
        };
        let (mut first, id) = run(profiles[0], &left, "first", false);
        assert!(wait_until(WAIT, || fx.started_count() == 1));
        let (mut second, joined) = run(profiles[1], &right, "second", false);
        assert_eq!(joined, id);
        let (mut isolated, own) = run(profiles[1], &right, "own", true);
        assert_ne!(own, id);
        assert!(wait_until(WAIT, || fx.started_count() == 2));
        assert_eq!(fx.started_marks(), ["first", "own"]);
        fx.release("own");
        assert!(isolated.wait_output(WAIT).success());
        fx.release("first");
        let original = first.wait_output(WAIT);
        let subscriber = second.wait_output(WAIT);
        assert!(original.success() && subscriber.success());
        assert_eq!(original.stdout, b"out-first\n");
        assert_eq!(original.stderr, b"err-first\n");
        let (mut cached, hit) = run("third", &right, "cached", false);
        assert_eq!(hit, id);
        let mut logs = client(&fx, home, "fourth");
        logs.args(["logs", &id]);
        for out in [
            subscriber,
            cached.wait_output(WAIT),
            fx.capture(logs, None).wait_output(WAIT),
        ] {
            assert!(out.success());
            assert_eq!(out.stdout, original.stdout);
            assert_eq!(out.stderr, original.stderr);
        }
        let mut history = client(&fx, home, "observer");
        history.arg("runs");
        let rows = json(&fx, history);
        assert_eq!(rows["runs"].as_array().unwrap().len(), 1);
        assert_eq!(rows["runs"][0]["id"], id);
        assert_eq!(rows["runs"][0]["cache_hits"], 1);
        let other = sandbox();
        let mut separate = client(&fx, other.path(), "observer");
        separate.arg("runs");
        assert_eq!(json(&fx, separate)["runs"], serde_json::json!([]));
        assert_eq!(fx.started_count(), 2);
    }
}

#[test]
fn teardown_releases_discovery_work_before_removing_home() {
    let fx = Fixture::new();
    let tmp = sandbox();
    let root = tmp.path().join(".local/share/vv-pool");
    let mut launch = client(&fx, tmp.path(), "test");
    launch.args(["--", "/bin/sh", "-c", "echo ready > ready; exec sleep 15"]);
    let mut active = fx.capture(launch, None);
    assert!(wait_until(WAIT, || fx.work().join("ready").exists()));
    fx.cleanup_pool(&root);
    assert_eq!(active.wait_output(SHORT).code, Some(143));
    let mut observer = client(&fx, tmp.path(), "other");
    observer.arg("status");
    assert_eq!(json(&fx, observer)["runs"], serde_json::json!([]));
}

#[test]
fn declared_xdg_inputs_separate_checks_but_not_capacity() {
    let fx = Fixture::new();
    let tmp = ProfileHome(&fx, sandbox());
    let home = tmp.1.path();
    config(home, 1);
    let repo = fx.init_repo("inputs");
    fs::write(
        repo.join("vv-pool.toml"),
        "[dedupe]\nenv=['XDG_DATA_HOME']\n",
    )
    .unwrap();
    fx.commit_all(&repo, "Declare an input");
    let script = fx.barrier_script("hold.sh");
    let submit = |name: &str| {
        let mut cmd = client(&fx, home, name);
        let file = fx.io_path(name);
        cmd.current_dir(&repo)
            .env("VV_MARK", name)
            .arg("--id-file")
            .arg(&file)
            .args(["--dedupe", "--", "/bin/sh", &script]);
        let child = fx.capture(cmd, None);
        (child, wait_id_file(&file, WAIT))
    };
    let (mut first, id) = submit("one");
    assert!(wait_until(WAIT, || fx.started_count() == 1));
    let (mut second, other) = submit("two");
    assert_ne!(id, other);
    let mut inspect = client(&fx, home, "one");
    inspect.args(["inspect", &other]);
    let result = json(&fx, inspect);
    assert_eq!(result["status"], "queued");
    assert_eq!(result["shareable"], true);
    fx.release("one");
    assert!(first.wait_output(WAIT).success());
    fx.release("two");
    assert!(second.wait_output(WAIT).success());
    assert_eq!(fx.started_marks(), ["one", "two"]);
    assert_eq!(fx.peak(), 1);
}
