//! Append-only run journal, replay client and completed-journal garbage collection.
//!
//! Journal format: a sequence of records `[tag: u8][len: u32 LE][payload: len bytes]`
//! where tag `0` is stdout and tag `1` is stderr. A record is never split across
//! writes; large payloads are split into multiple records. Readers ignore a
//! trailing incomplete record so a crashed writer never causes a torn read.

use crate::model::{self, Outcome};
use crate::store::journal_path;
use anyhow::{Context, Result, bail};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(test)]
const JOURNAL_FILE: &str = "journal";
pub const RESULT_FILE: &str = "result.json";

const TAG_STDOUT: u8 = 0;
const TAG_STDERR: u8 = 1;
const HEADER_LEN: usize = 5;
const CHUNK: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(30);

/// Single-writer append-only journal for one run directory.
pub struct Writer {
    file: File,
    len: u64,
    limit: u64,
}

impl Writer {
    pub fn new(dir: &Path, limit: u64) -> Result<Self> {
        fs::create_dir_all(dir)
            .with_context(|| format!("create run directory {}", dir.display()))?;
        let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
        let path = journal_path(dir);
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("open journal {}", path.display()))?;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o600));
        let len = file.metadata()?.len();
        Ok(Self { file, len, limit })
    }

    /// Append raw bytes from one stream. Fails without writing if the journal
    /// byte limit would be exceeded.
    pub fn append(&mut self, stderr: bool, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let tag = if stderr { TAG_STDERR } else { TAG_STDOUT };
        let records = data.len().div_ceil(CHUNK) as u64;
        let needed = (data.len() as u64).saturating_add(records.saturating_mul(HEADER_LEN as u64));
        if self.len.saturating_add(needed) > self.limit {
            bail!(
                "journal limit of {} bytes exceeded (current {}, append {})",
                self.limit,
                self.len,
                needed
            );
        }
        let mut buf = Vec::with_capacity(CHUNK + HEADER_LEN);
        for chunk in data.chunks(CHUNK) {
            buf.clear();
            buf.push(tag);
            buf.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
            buf.extend_from_slice(chunk);
            if let Err(err) = self.file.write_all(&buf) {
                self.len = self.file.metadata().map(|m| m.len()).unwrap_or(self.len);
                return Err(err.into());
            }
            self.len += buf.len() as u64;
        }
        Ok(())
    }

    /// Flush and sync the journal, returning its final file size in bytes.
    pub fn finish(self) -> Result<u64> {
        self.file.sync_all().context("sync journal")?;
        let len = self.file.metadata()?.len();
        Ok(len)
    }
}

/// Read `dir/result.json` if the run has a terminal outcome.
fn read_result(dir: &Path) -> Result<Option<Outcome>> {
    let path = dir.join(RESULT_FILE);
    match fs::read(&path) {
        Ok(data) => {
            let outcome = serde_json::from_slice(&data)
                .with_context(|| format!("parse {}", path.display()))?;
            Ok(Some(outcome))
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err).with_context(|| format!("read {}", path.display())),
    }
}

fn matches_filter(filter: Option<bool>, tag: u8) -> bool {
    match filter {
        None => true,
        Some(false) => tag == TAG_STDOUT,
        Some(true) => tag == TAG_STDERR,
    }
}

fn emit_bytes(filter: Option<bool>, tag: u8, data: &[u8]) -> Result<()> {
    if data.is_empty() || !matches_filter(filter, tag) {
        return Ok(());
    }
    if tag == TAG_STDOUT {
        let mut out = std::io::stdout().lock();
        out.write_all(data)?;
        out.flush()?;
    } else {
        let mut err = std::io::stderr().lock();
        err.write_all(data)?;
        err.flush()?;
    }
    Ok(())
}

fn parse_records<F>(pending: &mut Vec<u8>, mut handle: F) -> Result<usize>
where
    F: FnMut(u8, &[u8]) -> Result<()>,
{
    let total = pending.len();
    let mut pos = 0usize;
    while total - pos >= HEADER_LEN {
        let tag = pending[pos];
        if tag != TAG_STDOUT && tag != TAG_STDERR {
            bail!("corrupt journal record tag {tag}");
        }
        let len = u32::from_le_bytes([
            pending[pos + 1],
            pending[pos + 2],
            pending[pos + 3],
            pending[pos + 4],
        ]) as usize;
        if len > CHUNK {
            bail!("corrupt journal record length")
        }
        if total - pos - HEADER_LEN < len {
            break;
        }
        let start = pos + HEADER_LEN;
        let end = start + len;
        handle(tag, &pending[start..end])?;
        pos = end;
    }
    if pos > 0 {
        pending.drain(..pos);
    }
    Ok(pos)
}

/// Check framing before exposing any cached bytes. A damaged journal is a
/// miss, not a partial replay followed by a second copy of the output.
pub fn validated(dir: &Path, expected: u64) -> Result<File> {
    let path = journal_path(dir);
    anyhow::ensure!(fs::symlink_metadata(&path)?.is_file(), "not a journal");
    validate_open(&path, File::open(&path)?, expected)
}

fn validate_open(path: &Path, mut file: File, expected: u64) -> Result<File> {
    file.lock_shared()?;
    anyhow::ensure!(still_linked(&file, path)?, "journal evicted before lock");
    anyhow::ensure!(file.metadata()?.len() == expected, "journal size changed");
    let mut buf = vec![0; CHUNK];
    let mut pending = Vec::new();
    let mut consumed = 0;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        pending.extend_from_slice(&buf[..n]);
        consumed += parse_records(&mut pending, |_, _| Ok(()))? as u64;
    }
    anyhow::ensure!(
        pending.is_empty() && consumed == expected,
        "invalid journal"
    );
    Ok(file)
}

/// Emit the last `n` lines of the snapshot `[0, snapshot_end)` using two
/// bounded-memory passes, then leave state ready to continue from complete
/// records. `consumed` is set to the complete-record boundary and `pending`
/// keeps any trailing incomplete record for follow mode.
fn tail_snapshot<E>(
    file: &File,
    snapshot_end: u64,
    n: usize,
    filter: Option<bool>,
    emit: &mut E,
    consumed: &mut u64,
    pending: &mut Vec<u8>,
) -> Result<()>
where
    E: FnMut(u8, &[u8]) -> Result<()>,
{
    let mut buf = vec![0u8; CHUNK];
    let mut first_pending = Vec::new();
    let mut read_pos = 0u64;
    let mut newlines = 0usize;
    let mut total = 0usize;
    let mut last_byte = None;
    while read_pos < snapshot_end {
        let max = (snapshot_end - read_pos).min(CHUNK as u64) as usize;
        let got = file.read_at(&mut buf[..max], read_pos)?;
        if got == 0 {
            break;
        }
        read_pos += got as u64;
        first_pending.extend_from_slice(&buf[..got]);
        parse_records(&mut first_pending, |tag, data| {
            if matches_filter(filter, tag) && !data.is_empty() {
                total += data.len();
                newlines += data.iter().filter(|b| **b == b'\n').count();
                last_byte = Some(data[data.len() - 1]);
            }
            Ok(())
        })?;
    }
    let complete_end = read_pos - first_pending.len() as u64;
    let total_lines = newlines + usize::from(total > 0 && last_byte != Some(b'\n'));
    let mut skipping = total_lines.saturating_sub(n);

    let mut second_pending = Vec::new();
    let mut pos = 0u64;
    while pos < complete_end {
        let max = (complete_end - pos).min(CHUNK as u64) as usize;
        let got = file.read_at(&mut buf[..max], pos)?;
        if got == 0 {
            bail!("journal truncated during replay");
        }
        pos += got as u64;
        second_pending.extend_from_slice(&buf[..got]);
        parse_records(&mut second_pending, |tag, data| {
            if !matches_filter(filter, tag) || data.is_empty() {
                return Ok(());
            }
            if skipping > 0 {
                let mut i = 0usize;
                while i < data.len() {
                    if data[i] == b'\n' {
                        skipping -= 1;
                        if skipping == 0 {
                            if i + 1 < data.len() {
                                emit(tag, &data[i + 1..])?;
                            }
                            return Ok(());
                        }
                    }
                    i += 1;
                }
            } else {
                emit(tag, data)?;
            }
            Ok(())
        })?;
    }
    *consumed = complete_end;
    *pending = first_pending;
    Ok(())
}

/// Replay a run journal to the original stdout/stderr streams.
///
/// With `follow`, wait until a terminal `result.json` exists and the journal
/// has been drained to its recorded byte length. A missing journal (queued run)
/// is returned from immediately without `follow`, and polled every 30 ms with
/// `follow`. `tail` selects the last `n` lines of the initial snapshot and then
/// continues streaming live. `stderr`: `None` for both streams, `Some(false)`
/// for stdout only, `Some(true)` for stderr only.
pub fn replay(
    dir: &Path,
    follow: bool,
    tail: Option<usize>,
    stderr: Option<bool>,
    interrupt: &AtomicBool,
) -> Result<()> {
    let journal_path = journal_path(dir);
    let mut file: Option<File> = None;
    let mut consumed = 0u64;
    let mut pending: Vec<u8> = Vec::new();
    let mut tail_pending = tail;
    let mut buf = vec![0u8; CHUNK];

    loop {
        if interrupt.load(Ordering::Relaxed) {
            return Ok(());
        }

        let terminal = read_result(dir)?;

        if file.is_none() {
            match File::open(&journal_path) {
                Ok(f) => {
                    f.lock_shared()?;
                    file = Some(f);
                }
                Err(err) if err.kind() == ErrorKind::NotFound => {
                    if let Some(outcome) = &terminal {
                        if outcome.bytes == 0 {
                            return Ok(());
                        }
                        bail!(
                            "journal missing for run with recorded {} bytes",
                            outcome.bytes
                        );
                    }
                    if !follow {
                        return Ok(());
                    }
                    std::thread::sleep(POLL_INTERVAL);
                    continue;
                }
                Err(err) => {
                    return Err(err)
                        .with_context(|| format!("open journal {}", journal_path.display()));
                }
            }
        }

        if let Some(n) = tail_pending {
            let snapshot_end = match &terminal {
                Some(outcome) => outcome.bytes,
                None => file.as_ref().unwrap().metadata()?.len(),
            };
            let f = file.as_ref().unwrap();
            tail_snapshot(
                f,
                snapshot_end,
                n,
                stderr,
                &mut |tag, data| emit_bytes(stderr, tag, data),
                &mut consumed,
                &mut pending,
            )?;
            tail_pending = None;
        } else {
            loop {
                let read_pos = consumed + pending.len() as u64;
                let max = match &terminal {
                    Some(outcome) => {
                        outcome.bytes.saturating_sub(read_pos).min(CHUNK as u64) as usize
                    }
                    None => CHUNK,
                };
                if max == 0 {
                    break;
                }
                let got = file.as_ref().unwrap().read_at(&mut buf[..max], read_pos)?;
                if got == 0 {
                    break;
                }
                pending.extend_from_slice(&buf[..got]);
                let drained =
                    parse_records(&mut pending, |tag, data| emit_bytes(stderr, tag, data))?;
                consumed += drained as u64;
            }
        }

        if let Some(outcome) = &terminal {
            let read_pos = consumed + pending.len() as u64;
            if read_pos >= outcome.bytes {
                if !pending.is_empty() && matches!(outcome.status.as_str(), "succeeded" | "failed")
                {
                    bail!("incomplete journal record");
                }
                return Ok(());
            }
            let len = file.as_ref().unwrap().metadata()?.len();
            if len < outcome.bytes {
                bail!(
                    "journal truncated: {} bytes on disk, outcome records {}",
                    len,
                    outcome.bytes
                );
            }
            std::thread::sleep(POLL_INTERVAL);
            continue;
        }

        if !follow {
            return Ok(());
        }

        std::thread::sleep(POLL_INTERVAL);
    }
}

struct GcEntry {
    path: std::path::PathBuf,
    ended_ms: u64,
    size: u64,
}

/// Remove completed journals older than `retention_ms` or beyond `max_bytes`
/// total, oldest first. Only `journal` files are removed; metadata such as
/// `result.json` is retained. Readers holding a shared lock on a journal cause
/// that journal to be skipped.
pub fn gc(runs: &Path, retention_ms: u64, max_bytes: u64) -> Result<()> {
    let now = model::now();
    let iter = match fs::read_dir(runs) {
        Ok(iter) => iter,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
        Err(err) => {
            return Err(err).with_context(|| format!("read runs directory {}", runs.display()));
        }
    };
    let mut entries = Vec::new();
    for entry in iter {
        let entry = entry?;
        let path = entry.path();
        let file_type = match entry.file_type() {
            Ok(t) => t,
            Err(_) => continue,
        };
        if !file_type.is_dir() {
            continue;
        }
        let outcome = match read_result(&path) {
            Ok(Some(outcome)) => outcome,
            _ => continue,
        };
        let journal = journal_path(&path);
        let size = match fs::symlink_metadata(&journal) {
            Ok(meta) if meta.is_file() => meta.len(),
            _ => continue,
        };
        entries.push(GcEntry {
            path,
            ended_ms: outcome.ended_ms,
            size,
        });
    }
    entries.sort_by(|a, b| {
        a.ended_ms
            .cmp(&b.ended_ms)
            .then_with(|| a.path.cmp(&b.path))
    });

    let mut removed = vec![false; entries.len()];
    for (i, entry) in entries.iter().enumerate() {
        if now.saturating_sub(entry.ended_ms) >= retention_ms && try_remove_journal(&entry.path)? {
            removed[i] = true;
        }
    }

    let mut total: u64 = entries
        .iter()
        .enumerate()
        .filter(|(i, _)| !removed[*i])
        .map(|(_, entry)| entry.size)
        .sum();
    for (i, entry) in entries.iter().enumerate() {
        if total <= max_bytes {
            break;
        }
        if removed[i] {
            continue;
        }
        if try_remove_journal(&entry.path)? {
            removed[i] = true;
            total -= entry.size;
        }
    }
    Ok(())
}

fn try_remove_journal(dir: &Path) -> Result<bool> {
    if let Ok(pins) = fs::read_dir(dir.join("readers")) {
        for pin in pins {
            if crate::store::lock(&pin?.path())?.is_none() {
                return Ok(false);
            }
        }
    }
    let path = &journal_path(dir);
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(err).with_context(|| format!("open journal {} for gc", path.display()));
        }
    };
    match file.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
        Err(err) => return Err(err.into()),
    }
    if !still_linked(&file, path)? {
        return Ok(false);
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("remove journal {}", path.display())),
    }
}

fn still_linked(file: &File, path: &Path) -> Result<bool> {
    let file_meta = file.metadata()?;
    let path_meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    Ok(file_meta.dev() == path_meta.dev() && file_meta.ino() == path_meta.ino())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;

    #[test]
    fn eviction_between_open_and_lock_invalidates_the_candidate() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = make_run(tmp.path(), "cached", Some(model::now()), b"abc");
        let path = journal_path(&dir);
        let file = File::open(&path).unwrap();
        let len = file.metadata().unwrap().len();
        assert!(try_remove_journal(&dir).unwrap());
        assert!(validate_open(&path, file, len).is_err());
    }

    fn parse_all(bytes: &[u8]) -> Vec<(u8, Vec<u8>)> {
        let mut pending = bytes.to_vec();
        let mut events = Vec::new();
        parse_records(&mut pending, |tag, data| {
            events.push((tag, data.to_vec()));
            Ok(())
        })
        .unwrap();
        assert!(pending.is_empty());
        events
    }

    fn save_outcome(dir: &Path, code: i32, ended_ms: u64, bytes: u64) {
        let outcome = Outcome {
            status: "exited".into(),
            code,
            ended_ms,
            bytes,
        };
        store::save(&dir.join(RESULT_FILE), &outcome).unwrap();
    }

    struct TailResult {
        out: Vec<(u8, Vec<u8>)>,
        consumed: u64,
        pending: Vec<u8>,
    }

    fn tail_collect(dir: &Path, n: usize, filter: Option<bool>, end: Option<u64>) -> TailResult {
        let file = File::open(dir.join(JOURNAL_FILE)).unwrap();
        let snapshot_end = end.unwrap_or_else(|| file.metadata().unwrap().len());
        let mut out = Vec::new();
        let mut consumed = 0u64;
        let mut pending = Vec::new();
        tail_snapshot(
            &file,
            snapshot_end,
            n,
            filter,
            &mut |tag, data| {
                out.push((tag, data.to_vec()));
                Ok(())
            },
            &mut consumed,
            &mut pending,
        )
        .unwrap();
        TailResult {
            out,
            consumed,
            pending,
        }
    }

    #[test]
    fn writer_roundtrip_and_finish() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("run1");
        let mut w = Writer::new(&dir, 1024).unwrap();
        w.append(false, b"hello\n").unwrap();
        w.append(true, b"oops\n").unwrap();
        w.append(false, b"world\n").unwrap();
        let len = w.finish().unwrap();
        assert_eq!(len, 32);
        let bytes = fs::read(dir.join(JOURNAL_FILE)).unwrap();
        assert_eq!(bytes.len() as u64, len);
        let events = parse_all(&bytes);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0], (TAG_STDOUT, b"hello\n".to_vec()));
        assert_eq!(events[1], (TAG_STDERR, b"oops\n".to_vec()));
        assert_eq!(events[2], (TAG_STDOUT, b"world\n".to_vec()));
        let mode = fs::metadata(dir.join(JOURNAL_FILE))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600);
        let dmode = fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dmode, 0o700);
    }

    #[test]
    fn writer_empty_append_and_large_chunking() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("run2");
        let mut w = Writer::new(&dir, 1 << 20).unwrap();
        w.append(false, b"").unwrap();
        let big = vec![b'a'; CHUNK * 2 + 17];
        w.append(false, &big).unwrap();
        w.append(true, b"tail").unwrap();
        let len = w.finish().unwrap();
        let bytes = fs::read(dir.join(JOURNAL_FILE)).unwrap();
        assert_eq!(bytes.len() as u64, len);
        let events = parse_all(&bytes);
        assert_eq!(events.len(), 4);
        let mut joined = Vec::new();
        for (tag, data) in &events[..3] {
            assert_eq!(*tag, TAG_STDOUT);
            joined.extend_from_slice(data);
        }
        assert_eq!(joined, big);
        assert_eq!(events[3], (TAG_STDERR, b"tail".to_vec()));
    }

    #[test]
    fn writer_quota_rejects_without_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("run3");
        let mut w = Writer::new(&dir, 15).unwrap();
        w.append(false, b"12345").unwrap(); // 5 + 5 = 10 bytes
        let err = w.append(false, b"123456").unwrap_err(); // needs 11 more
        assert!(err.to_string().contains("limit"));
        let len = w.finish().unwrap();
        assert_eq!(len, 10);
        let events = parse_all(&fs::read(dir.join(JOURNAL_FILE)).unwrap());
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].1, b"12345");
    }

    #[test]
    fn writer_zero_limit_allows_only_empty() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("run4");
        let mut w = Writer::new(&dir, 0).unwrap();
        w.append(false, b"").unwrap();
        assert!(w.append(false, b"x").is_err());
        assert_eq!(w.finish().unwrap(), 0);
    }

    #[test]
    fn store_result_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("run5");
        fs::create_dir_all(&dir).unwrap();
        save_outcome(&dir, 0, 12345, 32);
        let got = read_result(&dir).unwrap().unwrap();
        assert_eq!(got.status, "exited");
        assert_eq!(got.code, 0);
        assert_eq!(got.ended_ms, 12345);
        assert_eq!(got.bytes, 32);
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![RESULT_FILE.to_string()]);
    }

    #[test]
    fn parse_partial_record_waits_for_rest() {
        let mut bytes = Vec::new();
        bytes.push(TAG_STDERR);
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(b"abc");
        bytes.push(TAG_STDOUT);
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(b"de");
        let mut pending = bytes;
        let mut events = Vec::new();
        let drained = parse_records(&mut pending, |tag, data| {
            events.push((tag, data.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(drained, 8);
        assert_eq!(events, vec![(TAG_STDERR, b"abc".to_vec())]);
        assert!(!pending.is_empty());
        pending.extend_from_slice(b"fgh");
        let drained = parse_records(&mut pending, |tag, data| {
            events.push((tag, data.to_vec()));
            Ok(())
        })
        .unwrap();
        assert_eq!(drained, 10);
        assert_eq!(events[1], (TAG_STDOUT, b"defgh".to_vec()));
        assert!(pending.is_empty());
    }

    #[test]
    fn corrupt_tag_is_an_error() {
        let mut pending = vec![9u8, 1, 0, 0, 0, b'x'];
        let err = parse_records(&mut pending, |_, _| Ok(())).unwrap_err();
        assert!(err.to_string().contains("corrupt"));
    }

    #[test]
    fn tail_selects_last_lines() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("tail");
        let mut w = Writer::new(&dir, 1 << 20).unwrap();
        w.append(false, b"a\nb\n").unwrap();
        w.append(true, b"e\n").unwrap();
        w.append(false, b"c").unwrap();
        let len = w.finish().unwrap();

        let all = tail_collect(&dir, 10, None, None);
        assert_eq!(all.consumed, len);
        assert!(all.pending.is_empty());
        assert_eq!(all.out.len(), 3);

        let last2 = tail_collect(&dir, 2, None, None);
        assert_eq!(
            last2.out,
            vec![(TAG_STDERR, b"e\n".to_vec()), (TAG_STDOUT, b"c".to_vec())]
        );
        let last1 = tail_collect(&dir, 1, None, None);
        assert_eq!(last1.out, vec![(TAG_STDOUT, b"c".to_vec())]);
        let zero = tail_collect(&dir, 0, None, None);
        assert!(zero.out.is_empty());
        let stderr_only = tail_collect(&dir, 1, Some(true), None);
        assert_eq!(stderr_only.out, vec![(TAG_STDERR, b"e\n".to_vec())]);
        let stdout_only = tail_collect(&dir, 1, Some(false), None);
        assert_eq!(stdout_only.out, vec![(TAG_STDOUT, b"c".to_vec())]);
    }

    #[test]
    fn tail_multiline_without_trailing_newline() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("multi");
        let mut w = Writer::new(&dir, 1 << 20).unwrap();
        w.append(false, b"l1\nl2\nl3").unwrap();
        w.finish().unwrap();
        let last2 = tail_collect(&dir, 2, None, None);
        assert_eq!(last2.out, vec![(TAG_STDOUT, b"l2\nl3".to_vec())]);
        let last1 = tail_collect(&dir, 1, None, None);
        assert_eq!(last1.out, vec![(TAG_STDOUT, b"l3".to_vec())]);
    }

    #[test]
    fn tail_keeps_incomplete_trailing_record_for_follow() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("partial");
        fs::create_dir_all(&dir).unwrap();
        let mut bytes = Vec::new();
        bytes.push(TAG_STDERR);
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(b"abc");
        let full_len = bytes.len() as u64;
        bytes.push(TAG_STDOUT);
        bytes.extend_from_slice(&5u32.to_le_bytes());
        bytes.extend_from_slice(b"de");
        fs::write(dir.join(JOURNAL_FILE), &bytes).unwrap();
        let result = tail_collect(&dir, 10, None, None);
        assert_eq!(result.out, vec![(TAG_STDERR, b"abc".to_vec())]);
        assert_eq!(result.consumed, full_len);
        assert_eq!(result.pending, bytes[full_len as usize..].to_vec());
    }

    #[test]
    fn replay_non_follow_returns_immediately_when_queued() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("queued");
        fs::create_dir_all(&dir).unwrap();
        let flag = AtomicBool::new(false);
        let start = std::time::Instant::now();
        replay(&dir, false, None, None, &flag).unwrap();
        replay(&dir, false, Some(0), None, &flag).unwrap();
        assert!(start.elapsed() < Duration::from_millis(200));
    }

    #[test]
    fn replay_polls_missing_journal_then_follows() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("queued");
        let dir_for_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let mut w = Writer::new(&dir_for_thread, 1 << 20).unwrap();
            w.append(false, b"hello from queued run\n").unwrap();
            let len = w.finish().unwrap();
            save_outcome(&dir_for_thread, 0, model::now(), len);
        });
        let flag = AtomicBool::new(false);
        replay(&dir, true, None, Some(true), &flag).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn replay_tail_zero_follow_on_empty_journal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("empty-journal");
        fs::create_dir_all(&dir).unwrap();
        File::create(dir.join(JOURNAL_FILE)).unwrap();
        let dir_for_thread = dir.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            let mut w = Writer::new(&dir_for_thread, 1 << 20).unwrap();
            w.append(true, b"live error\n").unwrap();
            let len = w.finish().unwrap();
            save_outcome(&dir_for_thread, 1, model::now(), len);
        });
        let flag = AtomicBool::new(false);
        // Filter stdout-only so the stderr record is parsed but not printed.
        replay(&dir, true, Some(0), Some(false), &flag).unwrap();
        handle.join().unwrap();
    }

    #[test]
    fn replay_returns_when_interrupted_while_waiting() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("empty");
        fs::create_dir_all(&dir).unwrap();
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let flag_ref = flag.clone();
        let dir_ref = dir.clone();
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            flag_ref.store(true, Ordering::Relaxed);
        });
        let start = std::time::Instant::now();
        replay(&dir_ref, true, Some(5), None, &flag).unwrap();
        assert!(start.elapsed() < Duration::from_secs(1));
        handle.join().unwrap();
    }

    #[test]
    fn replay_drains_completed_journal_and_tail() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("done");
        let mut w = Writer::new(&dir, 1 << 20).unwrap();
        w.append(false, b"line1\nline2\n").unwrap();
        w.append(true, b"errline\n").unwrap();
        let len = w.finish().unwrap();
        save_outcome(&dir, 0, model::now(), len);
        let flag = AtomicBool::new(false);
        replay(&dir, false, Some(0), None, &flag).unwrap();
        replay(&dir, true, Some(0), None, &flag).unwrap();

        let quiet = tmp.path().join("quiet");
        let mut w = Writer::new(&quiet, 1 << 20).unwrap();
        w.append(true, b"error only\n").unwrap();
        let len = w.finish().unwrap();
        save_outcome(&quiet, 1, model::now(), len);
        replay(&quiet, false, None, Some(false), &flag).unwrap();
    }

    #[test]
    fn read_result_missing_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(read_result(tmp.path()).unwrap().is_none());
    }

    fn make_run(
        runs: &Path,
        name: &str,
        ended_ms: Option<u64>,
        payload: &[u8],
    ) -> std::path::PathBuf {
        let dir = runs.join(name);
        let mut w = Writer::new(&dir, 1 << 20).unwrap();
        w.append(false, payload).unwrap();
        let len = w.finish().unwrap();
        if let Some(ended_ms) = ended_ms {
            save_outcome(&dir, 0, ended_ms, len);
        }
        dir
    }

    #[test]
    fn gc_retention_and_max_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        let runs = tmp.path().join("runs");
        fs::create_dir_all(&runs).unwrap();
        let now = model::now();
        let old = make_run(&runs, "old", Some(now.saturating_sub(10_000)), b"olddata");
        let active = make_run(&runs, "active", None, b"activedata");

        gc(&runs, 1_000, u64::MAX).unwrap();
        assert!(!old.join(JOURNAL_FILE).exists());
        assert!(old.join(RESULT_FILE).exists());
        assert!(active.join(JOURNAL_FILE).exists());

        let fresh1 = make_run(&runs, "f1", Some(now), b"xx");
        let fresh2 = make_run(&runs, "f2", Some(now + 1), b"yy");
        gc(&runs, u64::MAX, 0).unwrap();
        assert!(!fresh1.join(JOURNAL_FILE).exists());
        assert!(!fresh2.join(JOURNAL_FILE).exists());
        assert!(fresh1.join(RESULT_FILE).exists());
        assert!(fresh2.join(RESULT_FILE).exists());
        assert!(active.join(JOURNAL_FILE).exists());
    }

    #[test]
    fn gc_keeps_journal_with_active_reader_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let runs = tmp.path().join("runs");
        fs::create_dir_all(&runs).unwrap();
        let dir = make_run(&runs, "read", Some(model::now()), b"data");
        let journal = dir.join(JOURNAL_FILE);
        let reader = File::open(&journal).unwrap();
        reader.lock_shared().unwrap();

        gc(&runs, 0, 0).unwrap();
        assert!(journal.exists());
        // Other tests fork Git processes concurrently. Closing our descriptor
        // need not release a lock until every forked copy has reached exec.
        reader.unlock().unwrap();

        gc(&runs, 0, 0).unwrap();
        assert!(!journal.exists());
        assert!(dir.join(RESULT_FILE).exists());
    }

    #[test]
    fn gc_missing_runs_dir_is_ok() {
        let tmp = tempfile::tempdir().unwrap();
        gc(&tmp.path().join("absent"), 0, 0).unwrap();
    }
}
