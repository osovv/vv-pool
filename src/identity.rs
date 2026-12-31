//! Dedupe identity for a command request.
//!
//! `key` builds a versioned, unambiguous SHA-256 identity over the project,
//! checkout, command, executable, PATH, declared environment and optional salt.
//! Any failed or uncertain probe returns `None` (standalone, not joinable).

use crate::model::Spec;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Output, Stdio};

const KEY_ENCODING_VERSION: &[u8] = b"vv-pool identity v1";

#[derive(Default)]
struct ConfigData {
    project_id: Option<Vec<u8>>,
    env_names: Vec<Vec<u8>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    #[serde(default)]
    project: Option<ProjectSection>,
    #[serde(default)]
    dedupe: Option<DedupeSection>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectSection {
    #[serde(default)]
    id: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DedupeSection {
    #[serde(default)]
    env: Option<Vec<String>>,
}

/// Return the dedupe identity for `spec`, or `None` when the request must run
/// standalone (dirty checkout, unsupported repository shape, uncertain probe,
/// invalid environment, or an unresolvable executable).
pub fn key(spec: &Spec) -> Option<String> {
    let env = collect_env(spec)?;

    if spec.argv.is_empty() {
        return None;
    }
    for arg in &spec.argv {
        let bytes = arg.as_bytes();
        if bytes.contains(&0) {
            return None;
        }
    }
    if spec.argv[0].as_bytes().is_empty() {
        return None;
    }

    let cwd = fs::canonicalize(&spec.cwd).ok()?;
    if !cwd.is_dir() {
        return None;
    }

    let git = find_program(b"git", &env, &cwd)?;

    // Repository discovery uses the submitted cwd and submitted environment.
    let out = run_git(
        &git,
        &cwd,
        &spec.env,
        &["rev-parse", "--is-inside-work-tree"],
    )?;
    if !out.status.success() || out.stdout != b"true\n" {
        return None;
    }

    let out = run_git(
        &git,
        &cwd,
        &spec.env,
        &["rev-parse", "--show-superproject-working-tree"],
    )?;
    if !out.status.success() || !out.stdout.is_empty() {
        return None;
    }

    let out = run_git(&git, &cwd, &spec.env, &["rev-parse", "--show-toplevel"])?;
    if !out.status.success() {
        return None;
    }
    let toplevel_raw = path_from_git_line(&out.stdout, false)?;
    let toplevel_path = if toplevel_raw.is_absolute() {
        toplevel_raw
    } else {
        cwd.join(toplevel_raw)
    };
    let toplevel = fs::canonicalize(toplevel_path).ok()?;
    if !toplevel.is_dir() {
        return None;
    }

    let common_dir = git_common_dir(&git, &cwd, &spec.env)?;

    let head = read_head(&git, &cwd, &spec.env)?;

    let rel_cwd = cwd.strip_prefix(&toplevel).ok()?;
    let rel_cwd_bytes = rel_cwd.as_os_str().as_bytes();

    let config = read_config(&toplevel)?;

    // Submodule metadata at the worktree root is rejected conservatively;
    // actual gitlinks are also rejected by the index mode probe below.
    match fs::symlink_metadata(toplevel.join(".gitmodules")) {
        Ok(_) => return None,
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(_) => return None,
    }

    // Reject active sparse checkout or sparse index configurations.
    reject_true_config(&git, &toplevel, &spec.env, "core.sparseCheckout")?;
    reject_true_config(&git, &toplevel, &spec.env, "index.sparse")?;

    probe_index(&git, &toplevel, &spec.env)?;

    let out = run_git(
        &git,
        &toplevel,
        &spec.env,
        &[
            "status",
            "--porcelain=v2",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=none",
        ],
    )?;
    if !out.status.success() || !out.stdout.is_empty() {
        return None;
    }
    if read_head(&git, &cwd, &spec.env)? != head {
        return None;
    }

    let executable = find_program(spec.argv[0].as_bytes(), &env, &cwd)?;
    let exec_digest = sha256_file(&executable)?;
    if read_head(&git, &cwd, &spec.env)? != head {
        return None;
    }

    let mut encoded = Vec::new();
    push_bytes(&mut encoded, KEY_ENCODING_VERSION);
    encoded.extend(spec.mask.to_be_bytes());
    match &config.project_id {
        Some(id) => {
            encoded.push(b'E');
            push_bytes(&mut encoded, id);
        }
        None => {
            encoded.push(b'D');
            push_bytes(&mut encoded, common_dir.as_os_str().as_bytes());
        }
    }
    push_bytes(&mut encoded, &head);
    push_bytes(&mut encoded, rel_cwd_bytes);

    encoded.extend((spec.argv.len() as u64).to_be_bytes());
    for arg in &spec.argv {
        push_bytes(&mut encoded, arg.as_bytes());
    }
    push_bytes(&mut encoded, &exec_digest);

    push_encoded_path(
        &mut encoded,
        env.get(b"PATH".as_slice()).map(Vec::as_slice),
        &cwd,
        &toplevel,
    );

    encoded.extend((config.env_names.len() as u64).to_be_bytes());
    for name in &config.env_names {
        push_bytes(&mut encoded, name);
        match env.get(name.as_slice()) {
            None => encoded.push(0),
            Some(value) => {
                encoded.push(1);
                push_bytes(&mut encoded, value);
            }
        }
    }

    match &spec.salt {
        None => encoded.push(0),
        Some(salt) => {
            encoded.push(1);
            push_bytes(&mut encoded, salt.as_bytes());
        }
    }

    let mut hasher = Sha256::new();
    hasher.update(&encoded);
    let digest = hasher.finalize();
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(64);
    for byte in digest {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 0x0f) as usize] as char);
    }
    Some(result)
}

fn collect_env(spec: &Spec) -> Option<BTreeMap<Vec<u8>, Vec<u8>>> {
    let mut env = BTreeMap::new();
    for (key, value) in &spec.env {
        let key_bytes = key.as_bytes();
        let value_bytes = value.as_bytes();
        if key_bytes.is_empty()
            || key_bytes.contains(&b'=')
            || key_bytes.contains(&0)
            || value_bytes.contains(&0)
        {
            return None;
        }
        // Git environment overrides can redirect repository discovery, the
        // index, objects or config. Fail closed whenever any are present.
        if key_bytes.starts_with(b"GIT_") {
            return None;
        }
        if env
            .insert(key_bytes.to_vec(), value_bytes.to_vec())
            .is_some()
        {
            return None;
        }
    }
    Some(env)
}

fn read_config(root: &Path) -> Option<ConfigData> {
    let path = root.join("vv-pool.toml");
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Some(ConfigData::default()),
        Err(_) => return None,
        Ok(_) => {}
    }
    let bytes = fs::read(&path).ok()?;
    let text = std::str::from_utf8(&bytes).ok()?;
    let parsed: FileConfig = toml::from_str(text).ok()?;

    let project_id = match parsed.project {
        Some(section) => match section.id {
            Some(id) if !id.is_empty() => Some(id.into_bytes()),
            Some(_) => return None,
            None => None,
        },
        None => None,
    };

    let mut env_names = Vec::new();
    if let Some(dedupe) = parsed.dedupe
        && let Some(names) = dedupe.env
    {
        for name in names {
            let bytes = name.into_bytes();
            if !valid_env_name(&bytes) {
                return None;
            }
            env_names.push(bytes);
        }
    }
    env_names.sort();
    if env_names.windows(2).any(|pair| pair[0] == pair[1]) {
        return None;
    }

    Some(ConfigData {
        project_id,
        env_names,
    })
}

fn valid_env_name(name: &[u8]) -> bool {
    !name.is_empty() && !name.contains(&b'=') && !name.contains(&0)
}

fn run_git(git: &Path, cwd: &Path, env: &[(OsString, OsString)], args: &[&str]) -> Option<Output> {
    let mut command = Command::new(git);
    command
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k.as_os_str(), v.as_os_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
        .arg("--no-optional-locks")
        .arg("--no-pager")
        .arg("-c")
        .arg("core.fsmonitor=false")
        .arg("-c")
        .arg("core.untrackedCache=false");
    for arg in args {
        command.arg(arg);
    }
    command.output().ok()
}

fn read_head(git: &Path, cwd: &Path, env: &[(OsString, OsString)]) -> Option<Vec<u8>> {
    let out = run_git(git, cwd, env, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    if !out.status.success() {
        return None;
    }
    let head = strip_one_newline(&out.stdout)?;
    if !is_hex_oid(head) {
        return None;
    }
    Some(head.to_vec())
}

fn git_common_dir(git: &Path, cwd: &Path, env: &[(OsString, OsString)]) -> Option<PathBuf> {
    let out = run_git(
        git,
        cwd,
        env,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let raw = if out.status.success() {
        path_from_git_line(&out.stdout, false)?
    } else {
        // Fallback for Git versions without --path-format.
        let fallback = run_git(git, cwd, env, &["rev-parse", "--git-common-dir"])?;
        if !fallback.status.success() {
            return None;
        }
        let path = path_from_git_line(&fallback.stdout, false)?;
        if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        }
    };
    let canonical = fs::canonicalize(raw).ok()?;
    if !canonical.is_dir() {
        return None;
    }
    Some(canonical)
}

fn path_from_git_line(stdout: &[u8], allow_empty: bool) -> Option<PathBuf> {
    let raw = strip_one_newline(stdout)?;
    if raw.contains(&0) {
        return None;
    }
    if raw.is_empty() && !allow_empty {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(raw.to_vec())))
}

fn strip_one_newline(bytes: &[u8]) -> Option<&[u8]> {
    bytes.strip_suffix(b"\n")
}

fn is_hex_oid(value: &[u8]) -> bool {
    (value.len() == 40 || value.len() == 64)
        && value.iter().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn reject_true_config(
    git: &Path,
    cwd: &Path,
    env: &[(OsString, OsString)],
    name: &str,
) -> Option<()> {
    let out = run_git(git, cwd, env, &["config", "--bool", "--get", name])?;
    if out.status.success() {
        if out.stdout == b"false\n" {
            Some(())
        } else {
            None
        }
    } else if out.status.code() == Some(1) && out.stdout.is_empty() {
        Some(())
    } else {
        None
    }
}

fn probe_index(git: &Path, cwd: &Path, env: &[(OsString, OsString)]) -> Option<()> {
    let out = run_git(git, cwd, env, &["ls-files", "-v", "-z", "--full-name"])?;
    if !out.status.success() {
        return None;
    }
    let flags = split_z_records(&out.stdout)?;
    for record in &flags {
        // Only plain cached entries are allowed: no skip-worktree (S),
        // assume-unchanged (lowercase), unmerged or other special tags.
        if record.len() < 3 || record[0] != b'H' || record[1] != b' ' {
            return None;
        }
    }

    let out = run_git(git, cwd, env, &["ls-files", "--stage", "-z", "--full-name"])?;
    if !out.status.success() {
        return None;
    }
    let staged = split_z_records(&out.stdout)?;
    if staged.len() != flags.len() {
        return None;
    }
    for record in &staged {
        let tab = record.iter().position(|&b| b == b'\t')?;
        let meta = &record[..tab];
        let path = &record[tab + 1..];
        if path.is_empty() {
            return None;
        }
        let mut parts = meta.split(|&b| b == b' ');
        let mode = parts.next()?;
        let oid = parts.next()?;
        let stage = parts.next()?;
        if parts.next().is_some() {
            return None;
        }
        if !matches!(mode, b"100644" | b"100755" | b"120000") {
            return None;
        }
        if stage != b"0" || !is_hex_oid(oid) {
            return None;
        }
    }
    Some(())
}

fn split_z_records(bytes: &[u8]) -> Option<Vec<&[u8]>> {
    if bytes.is_empty() {
        return Some(Vec::new());
    }
    if !bytes.ends_with(&[0]) {
        return None;
    }
    let mut records = Vec::new();
    for record in bytes[..bytes.len() - 1].split(|&b| b == 0) {
        if record.is_empty() {
            return None;
        }
        records.push(record);
    }
    Some(records)
}

fn find_program(name: &[u8], env: &BTreeMap<Vec<u8>, Vec<u8>>, cwd: &Path) -> Option<PathBuf> {
    if name.is_empty() || name.contains(&0) {
        return None;
    }
    if name.contains(&b'/') {
        let path = PathBuf::from(OsString::from_vec(name.to_vec()));
        let candidate = if path.is_absolute() {
            path
        } else {
            cwd.join(path)
        };
        return check_executable(&candidate);
    }

    let path_value = env.get(b"PATH".as_slice())?;
    for segment in path_value.split(|&b| b == b':') {
        let directory = if segment.is_empty() {
            cwd.to_path_buf()
        } else {
            let entry = PathBuf::from(OsString::from_vec(segment.to_vec()));
            if entry.is_absolute() {
                entry
            } else {
                cwd.join(entry)
            }
        };
        let candidate = directory.join(OsStr::from_bytes(name));
        if let Some(found) = check_executable(&candidate) {
            return Some(found);
        }
    }
    None
}

fn check_executable(candidate: &Path) -> Option<PathBuf> {
    let meta = fs::metadata(candidate).ok()?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return None;
    }
    let canonical = fs::canonicalize(candidate).ok()?;
    let meta = fs::metadata(&canonical).ok()?;
    if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
        return None;
    }
    Some(canonical)
}

fn sha256_file(path: &Path) -> Option<[u8; 32]> {
    let mut file = File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    Some(out)
}

fn push_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend((bytes.len() as u64).to_be_bytes());
    out.extend(bytes);
}

fn push_encoded_path(out: &mut Vec<u8>, path_value: Option<&[u8]>, cwd: &Path, root: &Path) {
    match path_value {
        None => out.push(0),
        Some(value) => {
            out.push(1);
            let entries: Vec<&[u8]> = value.split(|&b| b == b':').collect();
            out.extend((entries.len() as u64).to_be_bytes());
            for entry in entries {
                let (tag, bytes) = normalize_path_entry(entry, cwd, root);
                out.push(tag);
                push_bytes(out, &bytes);
            }
        }
    }
}

fn normalize_path_entry(segment: &[u8], cwd: &Path, root: &Path) -> (u8, Vec<u8>) {
    let entry = Path::new(OsStr::from_bytes(segment));
    // Only leading parents of the canonical cwd are safe to resolve. A
    // component supplied by PATH may be a symlink, or may not exist at all.
    let mut base = cwd;
    let mut rest = entry;
    while base != root
        && let Ok(tail) = rest.strip_prefix("..")
        && let Some(parent) = base.parent()
    {
        base = parent;
        rest = tail;
    }
    let path = base.join(rest);
    if let Ok(relative) = path.strip_prefix(root)
        && !relative.components().any(|c| c == Component::ParentDir)
    {
        let local: PathBuf = relative.components().collect();
        return (b'R', local.into_os_string().into_vec());
    }
    // Preserve external spellings and anchor relative paths to their caller.
    (b'A', cwd.join(entry).into_os_string().into_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use tempfile::TempDir;

    fn system_path() -> OsString {
        std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin"))
    }

    fn os(bytes: &[u8]) -> OsString {
        OsString::from_vec(bytes.to_vec())
    }

    struct Repo {
        _tmp: TempDir,
        root: PathBuf,
        home: PathBuf,
        path: OsString,
    }

    impl Repo {
        fn new() -> Self {
            let tmp = tempfile::tempdir().unwrap();
            let root = tmp.path().canonicalize().unwrap().join("repo");
            let home = tmp.path().join("home");
            fs::create_dir_all(&root).unwrap();
            fs::create_dir_all(&home).unwrap();
            let path = system_path();
            let repo = Repo {
                _tmp: tmp,
                root: root.clone(),
                home,
                path,
            };
            repo.git(&root, &["init", "-q"]);
            repo
        }

        fn git(&self, cwd: &Path, args: &[&str]) -> Output {
            let mut cmd = Command::new("git");
            cmd.current_dir(cwd)
                .env_clear()
                .envs(self.env())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_TERMINAL_PROMPT", "0")
                .args(args);
            let out = cmd.output().unwrap();
            assert!(
                out.status.success(),
                "git {:?} failed: {}",
                args,
                String::from_utf8_lossy(&out.stderr)
            );
            out
        }

        fn write(&self, rel: &str, bytes: &[u8]) {
            let path = self.root.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).unwrap();
            }
            fs::write(path, bytes).unwrap();
        }

        fn commit(&self, message: &str) -> String {
            self.git(&self.root, &["add", "-A"]);
            self.git(
                &self.root,
                &[
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "-c",
                    "commit.gpgsign=false",
                    "commit",
                    "-q",
                    "-m",
                    message,
                ],
            );
            let out = self.git(&self.root, &["rev-parse", "HEAD"]);
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        }

        fn env(&self) -> Vec<(OsString, OsString)> {
            vec![
                (OsString::from("PATH"), self.path.clone()),
                (OsString::from("HOME"), self.home.as_os_str().to_os_string()),
                (
                    OsString::from("XDG_CONFIG_HOME"),
                    self.home.join(".config").into_os_string(),
                ),
            ]
        }

        fn spec(&self, cwd: &Path, argv: &[&str]) -> Spec {
            Spec {
                mask: 0o022,
                argv: argv.iter().map(OsString::from).collect(),
                cwd: cwd.to_path_buf(),
                env: self.env(),
                salt: None,
            }
        }
    }

    fn with_env(
        mut env: Vec<(OsString, OsString)>,
        key: &str,
        value: &str,
    ) -> Vec<(OsString, OsString)> {
        env.retain(|(k, _)| k.as_bytes() != key.as_bytes());
        env.push((OsString::from(key), OsString::from(value)));
        env
    }

    fn without_env(env: Vec<(OsString, OsString)>, key: &str) -> Vec<(OsString, OsString)> {
        env.into_iter()
            .filter(|(k, _)| k.as_bytes() != key.as_bytes())
            .collect()
    }

    fn baseline_repo() -> Repo {
        let repo = Repo::new();
        repo.write("tracked.txt", b"hello\n");
        repo.write(".gitignore", b"ignored.txt\n");
        repo.commit("initial");
        repo
    }

    fn is_key(value: &Option<String>) -> bool {
        value.as_ref().is_some_and(|k| {
            k.len() == 64 && k.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    }

    #[test]
    fn clean_repo_produces_stable_versioned_key() {
        let repo = baseline_repo();
        let spec = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        let first = key(&spec);
        assert!(is_key(&first), "expected key, got {first:?}");
        assert_eq!(first, key(&spec));

        let mut salted = spec.clone();
        salted.salt = Some(String::new());
        let empty_salt = key(&salted);
        assert!(is_key(&empty_salt));
        assert_ne!(first, empty_salt);

        salted.salt = Some("extra".into());
        let some_salt = key(&salted);
        assert!(is_key(&some_salt));
        assert_ne!(first, some_salt);
        assert_ne!(empty_salt, some_salt);
    }

    #[test]
    fn dirty_states_and_submodules_fail_closed() {
        let repo = baseline_repo();
        let spec = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        assert!(is_key(&key(&spec)));

        // Ignored untracked content is allowed.
        repo.write("ignored.txt", b"ignored\n");
        assert!(is_key(&key(&spec)));
        fs::remove_file(repo.root.join("ignored.txt")).unwrap();

        // Nonignored untracked content.
        repo.write("untracked.txt", b"u\n");
        assert_eq!(key(&spec), None);
        fs::remove_file(repo.root.join("untracked.txt")).unwrap();

        // Tracked modification.
        repo.write("tracked.txt", b"changed\n");
        let mut dirty_spec = spec.clone();
        dirty_spec.salt = Some("salt".into());
        assert_eq!(key(&dirty_spec), None);
        repo.write("tracked.txt", b"hello\n");
        assert!(is_key(&key(&spec)));

        // Staged/index change.
        repo.write("tracked.txt", b"staged\n");
        repo.git(&repo.root, &["add", "tracked.txt"]);
        assert_eq!(key(&spec), None);
        repo.git(&repo.root, &["reset", "-q", "--hard"]);
        assert!(is_key(&key(&spec)));

        // Hidden index entries.
        repo.git(
            &repo.root,
            &["update-index", "--skip-worktree", "tracked.txt"],
        );
        assert_eq!(key(&spec), None);
        repo.git(
            &repo.root,
            &["update-index", "--no-skip-worktree", "tracked.txt"],
        );
        assert!(is_key(&key(&spec)));
        repo.git(
            &repo.root,
            &["update-index", "--assume-unchanged", "tracked.txt"],
        );
        assert_eq!(key(&spec), None);
        repo.git(
            &repo.root,
            &["update-index", "--no-assume-unchanged", "tracked.txt"],
        );
        assert!(is_key(&key(&spec)));

        // Gitlink/submodule entry without .gitmodules.
        let head = String::from_utf8(repo.git(&repo.root, &["rev-parse", "HEAD"]).stdout)
            .unwrap()
            .trim()
            .to_string();
        repo.git(
            &repo.root,
            &[
                "update-index",
                "--add",
                "--cacheinfo",
                &format!("160000,{head},sub"),
            ],
        );
        repo.git(
            &repo.root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "add gitlink",
            ],
        );
        assert_eq!(key(&spec), None);

        // Any .gitmodules at the root is rejected even if the index is clean.
        let repo2 = baseline_repo();
        repo2.write(".gitmodules", b"[submodule \"x\"]\n");
        repo2.commit("gitmodules");
        let spec2 = repo2.spec(&repo2.root, &["/bin/sh", "-c", "true"]);
        assert_eq!(key(&spec2), None);
    }

    #[test]
    fn sparse_checkout_is_rejected() {
        let repo = baseline_repo();
        repo.write("dir/file.txt", b"f\n");
        repo.commit("add dir");
        let spec = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        assert!(is_key(&key(&spec)));

        repo.git(&repo.root, &["sparse-checkout", "init", "--cone"]);
        assert_eq!(key(&spec), None);

        repo.git(&repo.root, &["sparse-checkout", "disable"]);
        assert!(is_key(&key(&spec)));

        // Sparse index enabled without skip-worktree entries is also rejected.
        let repo2 = baseline_repo();
        repo2.git(&repo2.root, &["config", "index.sparse", "true"]);
        let spec2 = repo2.spec(&repo2.root, &["/bin/sh", "-c", "true"]);
        assert_eq!(key(&spec2), None);
    }

    #[test]
    fn unborn_non_repo_and_malformed_config_fail_closed() {
        let empty = tempfile::tempdir().unwrap();
        let spec = Spec {
            mask: 0o022,
            argv: vec![
                OsString::from("/bin/sh"),
                OsString::from("-c"),
                OsString::from("true"),
            ],
            cwd: empty.path().to_path_buf(),
            env: vec![
                (OsString::from("PATH"), system_path()),
                (
                    OsString::from("HOME"),
                    empty.path().as_os_str().to_os_string(),
                ),
            ],
            salt: None,
        };
        assert_eq!(key(&spec), None);

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        fs::create_dir_all(&home).unwrap();
        let repo_root = tmp.path().join("repo");
        let repo = Repo {
            _tmp: tmp,
            root: repo_root,
            home: home.clone(),
            path: system_path(),
        };
        fs::create_dir_all(&repo.root).unwrap();
        repo.git(&repo.root, &["init", "-q"]);
        let spec = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        assert_eq!(key(&spec), None); // no HEAD

        let repo = baseline_repo();
        let spec = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        for bad in [
            "[project\nid = 1\n",
            "[project]\nid = \"\"\n",
            "[project]\nid = 5\n",
            "[dedupe]\nenv = [\"A\", \"A\"]\n",
            "[dedupe]\nenv = [\"A=B\"]\n",
            "[dedupe]\nenv = [1]\n",
        ] {
            repo.replace_config(bad.as_bytes());
            assert!(
                repo.git(&repo.root, &["status", "--porcelain"])
                    .stdout
                    .is_empty()
            );
            assert_eq!(key(&spec), None, "config should fail: {bad:?}");
        }
        repo.replace_config(b"[dedupe]\nenv = [\"A\"]\n");
        assert!(is_key(&key(&spec)));
    }

    #[test]
    fn env_overrides_and_invalid_env_fail_closed() {
        let repo = baseline_repo();
        let base = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        assert!(is_key(&key(&base)));

        for name in [
            "GIT_DIR",
            "GIT_WORK_TREE",
            "GIT_INDEX_FILE",
            "GIT_COMMON_DIR",
            "GIT_OBJECT_DIRECTORY",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            "GIT_CONFIG_PARAMETERS",
            "GIT_CONFIG_COUNT",
            "GIT_CEILING_DIRECTORIES",
        ] {
            let mut spec = base.clone();
            spec.env = with_env(spec.env, name, "/tmp/elsewhere");
            assert_eq!(key(&spec), None, "override {name} should be rejected");
        }

        // A non-tree Git variable is also rejected conservatively.
        let mut benign = base.clone();
        benign.env = with_env(benign.env, "GIT_TERMINAL_PROMPT", "0");
        assert_eq!(key(&benign), None);

        // Missing PATH cannot resolve git/executable from the submitted env.
        let mut no_path = base.clone();
        no_path.env = without_env(no_path.env, "PATH");
        assert_eq!(key(&no_path), None);

        // Duplicate names and NUL values are rejected.
        let mut duplicate = base.clone();
        duplicate.env.push((OsString::from("PATH"), system_path()));
        assert_eq!(key(&duplicate), None);

        let mut nul = base.clone();
        nul.env.push((OsString::from("X"), os(b"a\0b")));
        assert_eq!(key(&nul), None);

        let mut empty_name = base.clone();
        empty_name
            .env
            .push((OsString::from(""), OsString::from("x")));
        assert_eq!(key(&empty_name), None);

        let mut equals_name = base.clone();
        equals_name
            .env
            .push((OsString::from("A=B"), OsString::from("x")));
        assert_eq!(key(&equals_name), None);

        let mut empty_argv = base.clone();
        empty_argv.argv.clear();
        assert_eq!(key(&empty_argv), None);

        let mut nul_argv = base.clone();
        nul_argv.argv.push(os(b"a\0b"));
        assert_eq!(key(&nul_argv), None);
    }

    #[test]
    fn argv_boundaries_and_non_utf8_bytes_are_exact() {
        let repo = baseline_repo();
        let a = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        let mut b = a.clone();
        b.argv = vec![OsString::from("/bin/sh"), OsString::from("-c true")];
        let key_a = key(&a);
        let key_b = key(&b);
        assert!(is_key(&key_a) && is_key(&key_b));
        assert_ne!(key_a, key_b);

        let mut c = a.clone();
        c.argv.push(os(b"\xff"));
        let mut d = a.clone();
        d.argv.push(os(b"\xfe"));
        let key_c = key(&c);
        let key_d = key(&d);
        assert!(is_key(&key_c) && is_key(&key_d));
        assert_ne!(key_c, key_d);

        // Non-UTF-8 declared env values differ byte-for-byte.
        repo.replace_config(b"[dedupe]\nenv = [\"RAW\"]\n");
        let mut e = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        e.env.push((OsString::from("RAW"), os(b"\xff")));
        let mut f = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        f.env.push((OsString::from("RAW"), os(b"\xfe")));
        let key_e = key(&e);
        let key_f = key(&f);
        assert!(is_key(&key_e) && is_key(&key_f));
        assert_ne!(key_e, key_f);

        // Env order does not change the key.
        let mut g = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        g.env.reverse();
        let h = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        // Same values, different order.
        assert_eq!(key(&g), key(&h));
    }

    impl Repo {
        fn replace_config(&self, bytes: &[u8]) {
            self.write("vv-pool.toml", bytes);
            self.commit("config");
        }
    }

    #[test]
    fn declared_env_absent_empty_and_value_differ() {
        let repo = baseline_repo();
        repo.write("vv-pool.toml", b"[dedupe]\nenv = [\"FOO\", \"BAR\"]\n");
        repo.commit("config");

        let base = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        let absent = key(&base);
        assert!(is_key(&absent));

        let mut empty = base.clone();
        empty.env.push((OsString::from("FOO"), OsString::from("")));
        let empty_key = key(&empty);
        assert!(is_key(&empty_key));
        assert_ne!(absent, empty_key);

        let mut value = base.clone();
        value.env.push((OsString::from("FOO"), OsString::from("x")));
        let value_key = key(&value);
        assert!(is_key(&value_key));
        assert_ne!(absent, value_key);
        assert_ne!(empty_key, value_key);

        // Undeclared environment changes do not affect the key.
        let mut undeclared = base.clone();
        undeclared
            .env
            .push((OsString::from("UNDECLARED"), OsString::from("1")));
        assert_eq!(absent, key(&undeclared));

        // Declaring a name makes it significant, even when absent.
        repo.write(
            "vv-pool.toml",
            b"[dedupe]\nenv = [\"FOO\", \"BAR\", \"UNDECLARED\"]\n",
        );
        repo.commit("config 2");
        let declared_absent = key(&base);
        let declared_present = key(&undeclared);
        assert!(is_key(&declared_absent) && is_key(&declared_present));
        assert_ne!(declared_absent, declared_present);
    }

    #[test]
    fn unknown_config_fields_fail_closed() {
        let repo = baseline_repo();
        let spec = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        for bad in [
            "[future]\nflag = true\n",
            "[project]\nid = \"p\"\nunknown = 1\n",
            "[dedupe]\nenv = []\nextra = \"x\"\n",
        ] {
            repo.write("vv-pool.toml", bad.as_bytes());
            repo.commit("bad config");
            assert_eq!(key(&spec), None, "config should fail: {bad:?}");
        }
        repo.write(
            "vv-pool.toml",
            b"[project]\nid = \"p\"\n[dedupe]\nenv = []\n",
        );
        repo.commit("good config");
        assert!(is_key(&key(&spec)));
    }

    #[test]
    fn path_parent_after_symlink_is_not_a_lexical_parent() {
        let repo = baseline_repo();
        let tools = repo._tmp.path().join("tools");
        fs::create_dir_all(tools.join("bin")).unwrap();
        fs::create_dir_all(tools.join("other/child")).unwrap();
        fs::create_dir_all(tools.join("other/bin")).unwrap();
        symlink("other/child", tools.join("link")).unwrap();
        let direct = tools.join("bin");
        let indirect = tools.join("link/../bin");
        assert_ne!(
            direct.canonicalize().unwrap(),
            indirect.canonicalize().unwrap()
        );

        let path_key = |entry: &Path| {
            let mut spec = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
            let mut path = entry.as_os_str().to_owned();
            path.push(":");
            path.push(&repo.path);
            spec.env = without_env(spec.env, "PATH");
            spec.env.push(("PATH".into(), path));
            key(&spec).expect("clean checkout")
        };
        assert_ne!(path_key(&direct), path_key(&indirect));
        assert_ne!(path_key(&direct), path_key(&tools.join("./bin")));

        symlink(&tools, repo.root.join("tools")).unwrap();
        repo.commit("local tools link");
        assert_ne!(
            path_key(Path::new("tools/bin")),
            path_key(Path::new("tools/link/../bin"))
        );
    }

    #[test]
    fn path_changes_key_and_checkout_local_entries_normalize() {
        let repo = baseline_repo();
        let base_path = repo.path.clone();
        let base = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        assert!(is_key(&key(&base)));

        let mut other_path = base.clone();
        other_path.env = with_env(
            other_path.env,
            "PATH",
            &format!("/opt/other/bin:{}", base_path.to_string_lossy()),
        );
        let key_base = key(&base);
        let key_other = key(&other_path);
        assert!(is_key(&key_other));
        assert_ne!(key_base, key_other);

        // Checkout-local absolute PATH entries normalize to repo-relative form.
        let local = repo.root.join("tools");
        fs::create_dir_all(&local).unwrap();
        let mut local_spec = base.clone();
        local_spec.env = with_env(
            local_spec.env,
            "PATH",
            &format!("{}:{}", local.display(), base_path.to_string_lossy()),
        );
        let local_key = key(&local_spec);
        assert!(is_key(&local_key));

        // Same relative PATH entry through a cwd inside the repo and lexical ../.
        fs::create_dir_all(repo.root.join("sub")).unwrap();
        let mut sub_spec = repo.spec(&repo.root.join("sub"), &["/bin/sh", "-c", "true"]);
        sub_spec.env = with_env(
            sub_spec.env,
            "PATH",
            &format!("../tools:{}", base_path.to_string_lossy()),
        );
        let sub_key = key(&sub_spec);
        assert!(is_key(&sub_key));
        // Different repo-relative cwd still changes identity, so compare via
        // a root-cwd spec using the equivalent absolute path spelling.
        let mut dotdot_root = base.clone();
        dotdot_root.env = with_env(
            dotdot_root.env,
            "PATH",
            &format!(
                "{}/./tools:{}",
                repo.root.display(),
                base_path.to_string_lossy()
            ),
        );
        assert_eq!(local_key, key(&dotdot_root));
    }

    fn make_executable(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
        let mut perms = fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn executable_digest_resolution_and_failures() {
        let repo = baseline_repo();
        let bin = repo._tmp.path().join("bin");
        let tool = bin.join("mytool");
        make_executable(&tool, b"#!/bin/sh\necho one\n");
        let tool2 = bin.join("linktool");
        symlink(&tool, &tool2).unwrap();

        let mut spec = repo.spec(&repo.root, &["mytool"]);
        spec.env = with_env(
            spec.env,
            "PATH",
            &format!("{}:{}", bin.display(), repo.path.to_string_lossy()),
        );
        let first = key(&spec);
        assert!(is_key(&first), "{first:?}");

        // Resolving through a symlink with the same content is equivalent only
        // for the executable digest; argv[0] still differs here.
        let mut via_link = spec.clone();
        via_link.argv = vec![OsString::from("linktool")];
        let link_key = key(&via_link);
        assert!(is_key(&link_key));
        assert_ne!(first, link_key);

        // Digest changes when executable bytes change (HEAD/tree unchanged).
        make_executable(&tool, b"#!/bin/sh\necho two\n");
        let second = key(&spec);
        assert!(is_key(&second));
        assert_ne!(first, second);

        // Missing / non-executable executables fail closed.
        let mut missing = spec.clone();
        missing.argv = vec![OsString::from("no-such-tool")];
        assert_eq!(key(&missing), None);
        let not_exec = bin.join("plain");
        fs::write(&not_exec, b"plain").unwrap();
        let mut nonexec = spec.clone();
        nonexec.argv = vec![OsString::from("plain")];
        assert_eq!(key(&nonexec), None);

        // Relative explicit path works from cwd.
        let rel_tool = repo.root.join("subtool");
        make_executable(&rel_tool, b"#!/bin/sh\necho rel\n");
        // Untracked executable would make the repo dirty; commit it.
        repo.commit("add tool");
        let rel_spec = repo.spec(&repo.root, &["./subtool", "arg"]);
        let rel_key = key(&rel_spec);
        assert!(is_key(&rel_key));
        let mut abs_spec = rel_spec.clone();
        abs_spec.argv[0] = rel_tool.as_os_str().to_os_string();
        // argv[0] differs so keys differ, but both resolve.
        assert!(is_key(&key(&abs_spec)));
    }

    #[test]
    fn worktrees_and_clones_identity_rules() {
        let repo = baseline_repo();
        repo.write("sub/inside.txt", b"in\n");
        repo.commit("subdir");

        let wt = repo._tmp.path().canonicalize().unwrap().join("wt");
        let wt_str = wt.to_str().unwrap();
        repo.git(&repo.root, &["worktree", "add", "--detach", wt_str, "HEAD"]);

        let root_spec = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        let wt_root_spec = Spec {
            cwd: wt.clone(),
            ..repo.spec(&wt, &["/bin/sh", "-c", "true"])
        };
        let root_key = key(&root_spec);
        let wt_key = key(&wt_root_spec);
        assert!(is_key(&root_key));
        assert_eq!(root_key, wt_key);

        let root_sub = repo.spec(&repo.root.join("sub"), &["/bin/sh", "-c", "true"]);
        let wt_sub = repo.spec(&wt.join("sub"), &["/bin/sh", "-c", "true"]);
        let root_sub_key = key(&root_sub);
        let wt_sub_key = key(&wt_sub);
        assert!(is_key(&root_sub_key));
        assert_eq!(root_sub_key, wt_sub_key);
        assert_ne!(root_key, root_sub_key);

        // Checkout-local PATH normalization applies across worktrees too.
        let mut root_p = root_spec.clone();
        root_p.env = with_env(
            root_p.env,
            "PATH",
            &format!(
                "{}:{}",
                repo.root.join("tools").display(),
                repo.path.to_string_lossy()
            ),
        );
        let mut wt_p = wt_root_spec.clone();
        wt_p.env = with_env(
            wt_p.env,
            "PATH",
            &format!(
                "{}:{}",
                wt.join("tools").display(),
                repo.path.to_string_lossy()
            ),
        );
        let root_p_key = key(&root_p);
        assert!(is_key(&root_p_key));
        assert_eq!(root_p_key, key(&wt_p));

        // Independent clone without explicit project id differs.
        let clone = repo._tmp.path().join("clone");
        repo.git(
            repo._tmp.path(),
            &[
                "clone",
                "-q",
                repo.root.to_str().unwrap(),
                clone.to_str().unwrap(),
            ],
        );
        let clone_spec = repo.spec(&clone, &["/bin/sh", "-c", "true"]);
        let clone_key = key(&clone_spec);
        assert!(is_key(&clone_key));
        assert_ne!(root_key, clone_key);

        // Explicit project id in the root vv-pool.toml makes clones share.
        repo.write("vv-pool.toml", b"[project]\nid = \"shared-project\"\n");
        let shared_head = repo.commit("project id");
        // The clone was created before the config commit; fetch and reset it.
        repo.git(&clone, &["fetch", "-q", "origin"]);
        repo.git(&clone, &["reset", "-q", "--hard", &shared_head]);
        let root2 = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        let clone2 = repo.spec(&clone, &["/bin/sh", "-c", "true"]);
        let root2_key = key(&root2);
        let clone2_key = key(&clone2);
        assert!(is_key(&root2_key) && is_key(&clone2_key));
        assert_eq!(root2_key, clone2_key);

        // Same explicit id but different commit (equal tree) differs by HEAD.
        repo.git(
            &repo.root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "empty",
            ],
        );
        let moved_head = repo.spec(&repo.root, &["/bin/sh", "-c", "true"]);
        let moved_key = key(&moved_head);
        assert!(is_key(&moved_key));
        assert_ne!(root2_key, moved_key);
    }

    #[test]
    fn cwd_must_be_inside_repo_and_config_is_root_only() {
        let repo = baseline_repo();
        let outside = repo._tmp.path().join("outside");
        fs::create_dir_all(&outside).unwrap();
        let mut spec = repo.spec(&outside, &["/bin/sh", "-c", "true"]);
        assert_eq!(key(&spec), None);

        // A malformed parent vv-pool.toml must not affect a child repo.
        let parent = repo._tmp.path().join("parent");
        fs::create_dir_all(&parent).unwrap();
        fs::write(parent.join("vv-pool.toml"), b"this is not toml [[[").unwrap();
        let child = parent.join("child");
        fs::create_dir_all(&child).unwrap();
        fs::write(child.join("f.txt"), b"x").unwrap();
        repo.git(&child, &["init", "-q"]);
        repo.git(&child, &["add", "-A"]);
        repo.git(
            &child,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "init",
            ],
        );
        let child_spec = repo.spec(&child, &["/bin/sh", "-c", "true"]);
        let child_key = key(&child_spec);
        assert!(is_key(&child_key), "parent config leaked: {child_key:?}");

        // A malformed child vv-pool.toml in the repo root fails closed.
        fs::write(child.join("vv-pool.toml"), b"this is not toml [[[").unwrap();
        repo.git(&child, &["add", "-A"]);
        repo.git(
            &child,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "bad config",
            ],
        );
        assert_eq!(key(&child_spec), None);

        // cwd inside .git is rejected.
        spec.cwd = repo.root.join(".git");
        let inside_git = repo.spec(&repo.root.join(".git"), &["/bin/sh", "-c", "true"]);
        assert_eq!(key(&inside_git), None);
    }

    #[test]
    fn non_utf8_tracked_path_and_cwd_on_supporting_filesystems() {
        let repo = baseline_repo();
        // Non-UTF-8 tracked path and cwd.
        let dir_name = os(b"dir\xff");
        let dir = repo.root.join(&dir_name);
        if let Err(err) = fs::create_dir(&dir) {
            // APFS can reject malformed UTF-8 before Git sees the path.
            if cfg!(target_os = "macos")
                && matches!(err.raw_os_error(), Some(libc::EILSEQ | libc::EINVAL))
            {
                eprintln!("filesystem rejects non-UTF-8 names: {err}");
                assert_eq!(key(&repo.spec(&dir, &["/bin/sh"])), None);
                return;
            }
            panic!("creating non-UTF-8 directory: {err}");
        }
        fs::write(dir.join("f.txt"), b"x").unwrap();
        repo.git(&repo.root, &["add", "-A"]);
        repo.git(
            &repo.root,
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                "nonutf8",
            ],
        );
        let spec = repo.spec(&dir, &["/bin/sh", "-c", "true"]);
        let k = key(&spec);
        assert!(is_key(&k), "{k:?}");

        // A non-UTF-8 path segment in argv preserves exact boundaries.
        let mut other = spec.clone();
        other.argv.push(os(b"\x80"));
        assert_ne!(k, key(&other));
    }
}
