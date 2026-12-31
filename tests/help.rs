use std::{path::Path, process::Command};

const BIN: &str = env!("CARGO_BIN_EXE_vv-pool");

fn help(args: &[&str], home: &Path) -> String {
    let output = Command::new(BIN)
        .env("VV_POOL_HOME", home)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{args:?}: {output:?}");
    assert!(output.stderr.is_empty(), "{args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn all_help_routes_work_offline_without_creating_a_pool() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("unused");
    let invalid = Path::new("not-an-absolute-home");
    for (name, topics) in [
        (
            "",
            &[
                "--dedupe",
                "--cache",
                "VV_POOL_FORCE",
                "VV_POOL_NO_CACHE",
                "VV_POOL_VERBOSE",
                "VV_POOL_HOME",
                "HOME",
                "vv-pool paths",
                "concurrency = 2",
                "--id-file",
            ][..],
        ),
        ("paths", &["--json", "VV_POOL_HOME", "XDG"]),
        ("status", &["--json", "quarantined"]),
        ("runs", &["--json", "oldest first"]),
        ("stats", &["--json", "cache_hits", "avoided_ms"]),
        ("inspect", &["--json", "stale"]),
        (
            "logs",
            &["--tail", "--follow", "--stdout", "--stderr", "Ctrl+C"],
        ),
        ("wait", &["recorded code", "Ctrl+C"]),
        ("cancel", &["every caller", "Ctrl+C", "SIGTERM"]),
        ("help", &["vv-pool help logs"]),
    ] {
        let mut args = Vec::new();
        let mut named = vec!["help"];
        if !name.is_empty() {
            args.push(name);
            named.push(name);
        }
        args.push("--help");
        let full = help(&args, &home);
        assert_eq!(full, help(&named, invalid), "{name}");
        *args.last_mut().unwrap() = "-h";
        let short = help(&args, invalid);
        assert!(
            short.contains("Usage:") && short.len() < full.len(),
            "{name}"
        );
        assert!(
            full.contains("Examples:") && full.contains("Exit"),
            "{name}"
        );
        for topic in topics {
            assert!(full.contains(topic), "{name}: missing {topic}");
        }
        if matches!(name, "inspect" | "logs" | "wait" | "cancel") {
            assert!(full.contains("16-digit hexadecimal run ID"), "{name}");
            assert!(full.contains("vv-pool runs") || full.contains("vv-pool status"));
        }
    }
    assert!(!home.exists());
}

#[test]
fn help_names_cannot_execute_commands_and_child_help_is_passed_through() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("pool");
    for args in [
        vec!["help", "unknown"],
        vec!["help", "--", "sh", "-c", "touch marker"],
    ] {
        let out = Command::new(BIN)
            .current_dir(tmp.path())
            .env("VV_POOL_HOME", &home)
            .args(args)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty() && !out.stderr.is_empty());
        assert!(!tmp.path().join("marker").exists());
        assert!(!home.exists());
    }
    let text = help(
        &["--", "/bin/sh", "-c", "echo \"$1\"", "child", "--help"],
        &home,
    );
    assert_eq!(text, "--help\n");
}
