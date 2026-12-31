use crate::model::{Outcome, Receipt, Run, now};
use crate::store::{Paths, SOCKET, read};
use serde_json::{Value, json};
use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    fmt::Write as _,
    fs,
    io::{self, Write as _},
    path::Path,
};

const ACTIVE: [&str; 3] = ["queued", "running", "stopping"];

struct Entry {
    run: Run,
    outcome: Option<Outcome>,
    status: String,
    accepted: u64,
    cache_hits: u64,
    quarantined: bool,
    stopping: bool,
    journal_bytes: u64,
    wait_ms: u64,
    duration_ms: u64,
}

fn lower(status: &str) -> String {
    let status = status.trim().to_ascii_lowercase();
    if status.is_empty() {
        "unknown".into()
    } else {
        status
    }
}

fn deliveries(dir: &Path) -> (u64, u64) {
    let Ok(items) = fs::read_dir(dir.join("accepted")) else {
        return (0, 0);
    };
    items
        .flatten()
        .filter(|item| {
            !item.file_name().to_string_lossy().starts_with('.')
                && item.file_type().is_ok_and(|kind| kind.is_file())
        })
        .fold((0, 0), |(all, hits), item| {
            (
                all + 1,
                hits + u64::from(item.path().extension().is_some_and(|s| s == "cache")),
            )
        })
}

fn entry(dir: &Path, mut run: Run, now_ms: u64) -> Entry {
    let outcome = read::<Outcome>(&dir.join("result.json")).ok();
    let (accepted, cache_hits) = deliveries(dir);
    // Pins precede the atomic receipt. Count only committed assignments, so
    // a retried submit cannot double-count or credit a different attempt.
    if let Ok(pins) = fs::read_dir(dir.join("readers")) {
        let requests = dir.join("../../requests");
        run.requests = pins
            .flatten()
            .filter(|pin| {
                let path = requests.join(pin.file_name()).with_extension("json");
                read::<Receipt>(&path).is_ok_and(|receipt| receipt.id() == run.id)
            })
            .count() as u64;
    }
    let stopping = dir.join("cancel").exists();
    let quarantined = dir.join("quarantine").exists();
    // A quarantined slot stays active until proven safe, even with a provisional result.
    let status = if quarantined {
        "quarantined".into()
    } else if let Some(outcome) = &outcome {
        lower(&outcome.status)
    } else if stopping {
        "stopping".into()
    } else if run.started_ms.is_some() {
        "running".into()
    } else {
        "queued".into()
    };
    let wait_ms = match run.started_ms {
        Some(started) => started.saturating_sub(run.created_ms),
        None => outcome
            .as_ref()
            .map_or(now_ms, |o| o.ended_ms)
            .saturating_sub(run.created_ms),
    };
    let duration_ms = match (run.started_ms, &outcome) {
        (Some(started), Some(outcome)) if !quarantined => outcome.ended_ms.saturating_sub(started),
        (Some(started), _) => now_ms.saturating_sub(started),
        _ => 0,
    };
    let journal_bytes = fs::metadata(crate::store::journal_path(dir))
        .map(|meta| meta.len())
        .unwrap_or(0);
    Entry {
        run,
        outcome,
        status,
        accepted,
        cache_hits,
        quarantined,
        stopping,
        journal_bytes,
        wait_ms,
        duration_ms,
    }
}

fn entries(root: &Path) -> anyhow::Result<Vec<Entry>> {
    let runs = match fs::read_dir(root.join("runs")) {
        Ok(runs) => runs,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let now_ms = now();
    let mut entries: Vec<Entry> = runs
        .flatten()
        .map(|item| item.path())
        .filter(|dir| dir.is_dir())
        .filter_map(|dir| Some((dir.clone(), read::<Run>(&dir.join("run.json")).ok()?)))
        .map(|(dir, run)| entry(&dir, run, now_ms))
        .collect();
    entries.sort_by(|a, b| {
        a.run
            .created_ms
            .cmp(&b.run.created_ms)
            .then_with(|| a.run.id.cmp(&b.run.id))
    });
    Ok(entries)
}

fn is_active(entry: &Entry) -> bool {
    entry.quarantined || (entry.outcome.is_none() && ACTIVE.contains(&entry.status.as_str()))
}

fn row(entry: &Entry) -> Value {
    let outcome = entry.outcome.as_ref();
    json!({
        "id": entry.run.id,
        "status": entry.status,
        "requests": entry.run.requests,
        "command": entry.run.command,
        "shareable": entry.run.key.is_some(),
        "accepted": entry.accepted,
        "cache_hits":entry.cache_hits,
        "created_ms": entry.run.created_ms,
        "started_ms": entry.run.started_ms,
        "ended_ms": outcome.map(|o| o.ended_ms),
        "code": outcome.map(|o| o.code),
        "bytes": outcome.map(|o| o.bytes),
        "wait_ms": entry.wait_ms,
        "duration_ms": entry.duration_ms,
    })
}

fn one_line(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

fn emit(json_output: bool, value: &Value, human: &str) -> anyhow::Result<()> {
    let text = if json_output {
        serde_json::to_string(value)?
    } else {
        human.trim_end_matches('\n').to_owned()
    };
    let mut stdout = io::stdout().lock();
    stdout.write_all(text.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.flush()?;
    Ok(())
}

pub fn paths(json_output: bool) -> anyhow::Result<()> {
    let Paths {
        config,
        data,
        cache,
    } = Paths::resolve()?;
    let mode = if cache.is_some() {
        "default"
    } else {
        "override"
    };
    let cache = cache.as_ref().unwrap_or(&data);
    let socket = data.join(SOCKET);
    // Both layouts derive every field from the same root. Do not silently
    // collapse two different byte paths to the same replacement text or null.
    anyhow::ensure!(data.to_str().is_some(), "paths requires a UTF-8 pool root");
    let human = format!(
        "mode: {mode}\nconfig: {}\ndata: {}\ncache: {}\nsocket: {}",
        config.display(),
        data.display(),
        cache.display(),
        socket.display()
    );
    let value = json!({
        "version": 1, "mode": mode, "config": config, "data": data,
        "cache": cache, "socket": socket
    });
    emit(json_output, &value, &human)
}

fn show_list(entries: &[Entry], mode: &str, json_output: bool) -> anyhow::Result<()> {
    let active_only = mode == "status";
    let selected: Vec<&Entry> = entries
        .iter()
        .filter(|e| !active_only || is_active(e))
        .collect();
    let rows: Vec<Value> = selected.iter().map(|e| row(e)).collect();
    let value = json!({ "version": 1, "runs": rows });
    let mut human = format!(
        "{} runs: {}\n",
        if active_only { "active" } else { "total" },
        selected.len()
    );
    if selected.is_empty() {
        human.push_str("none\n");
    } else {
        let _ = writeln!(
            human,
            "ID\tSTATUS\tREQUESTS\tSHAREABLE\tWAIT_MS\tDURATION_MS\tCOMMAND"
        );
        for e in selected {
            let _ = writeln!(
                human,
                "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                e.run.id,
                e.status,
                e.run.requests,
                if e.run.key.is_some() { "yes" } else { "no" },
                e.wait_ms,
                e.duration_ms,
                one_line(&e.run.command)
            );
        }
    }
    emit(json_output, &value, &human)
}

fn inspect_value(root: &Path, id: Option<&str>) -> anyhow::Result<Value> {
    let Some(id) = id else {
        anyhow::bail!("inspect requires a run id")
    };
    let dir = root.join("runs").join(id);
    let run =
        read::<Run>(&dir.join("run.json")).map_err(|_| anyhow::anyhow!("run not found: {id}"))?;
    let entry = entry(&dir, run, now());
    let mut value = row(&entry);
    let object = value.as_object_mut().expect("row is an object");
    object.insert("version".into(), json!(1));
    object.insert("journal_bytes".into(), json!(entry.journal_bytes));
    object.insert("quarantined".into(), json!(entry.quarantined));
    object.insert("stopping".into(), json!(entry.stopping));
    if entry.quarantined {
        object.insert(
            "quarantine_reason".into(),
            json!("slot unsafe: process-group termination not established"),
        );
        object.insert(
            "recovery".into(),
            json!("verify process-group termination or host reboot, then clear quarantine"),
        );
    }
    Ok(value)
}

fn show_inspect(root: &Path, id: Option<&str>, json_output: bool) -> anyhow::Result<()> {
    let value = inspect_value(root, id)?;
    let field = |key: &str| match value.get(key) {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Null) | None => "-".into(),
        Some(other) => other.to_string(),
    };
    let mut human = String::new();
    for key in [
        "id",
        "status",
        "command",
        "requests",
        "shareable",
        "accepted",
        "cache_hits",
        "wait_ms",
        "duration_ms",
        "journal_bytes",
        "created_ms",
        "started_ms",
        "ended_ms",
        "code",
        "bytes",
    ] {
        let text = if key == "command" {
            one_line(&field(key))
        } else {
            field(key)
        };
        let _ = writeln!(human, "{key}: {text}");
    }
    if value.get("stopping") == Some(&json!(true)) && value.get("ended_ms") == Some(&Value::Null) {
        human.push_str("cancel: requested\n");
    }
    if value.get("quarantined") == Some(&json!(true)) {
        let _ = writeln!(human, "quarantine: {}", field("quarantine_reason"));
        let _ = writeln!(human, "recovery: {}", field("recovery"));
    }
    emit(json_output, &value, &human)
}

fn peak_concurrency(entries: &[Entry]) -> u64 {
    let mut intervals: Vec<(u64, u64)> = entries
        .iter()
        .filter_map(|e| {
            let start = e.run.started_ms?;
            let end = e
                .outcome
                .as_ref()
                .map_or(u64::MAX, |o| o.ended_ms.max(start));
            Some((start, end))
        })
        .collect();
    intervals.sort_by_key(|&(start, _)| start);
    let mut ends: BinaryHeap<Reverse<u64>> = BinaryHeap::new();
    let mut peak = 0;
    for (start, end) in intervals {
        while ends.peek().is_some_and(|Reverse(top)| *top <= start) {
            ends.pop();
        }
        ends.push(Reverse(end));
        peak = peak.max(ends.len());
    }
    peak as u64
}

fn stats(entries: &[Entry]) -> Value {
    let (mut queued, mut running, mut stopping, mut quarantined) = (0u64, 0u64, 0u64, 0u64);
    let (mut completed, mut cancelled, mut stale) = (0u64, 0u64, 0u64);
    let (mut requests, mut accepted) = (0u64, 0u64);
    let mut cache_hits = 0;
    let mut joined = 0u64;
    let (mut avoided_runs, mut avoided_ms) = (0u64, 0u64);
    let (mut total_wait, mut total_duration, mut duration_count) = (0u64, 0u64, 0u64);
    for e in entries {
        requests = requests.saturating_add(e.run.requests);
        joined = joined.saturating_add(e.run.requests.saturating_sub(1));
        accepted = accepted.saturating_add(e.accepted);
        cache_hits += e.cache_hits;
        total_wait = total_wait.saturating_add(e.wait_ms);
        if e.run.started_ms.is_some() {
            total_duration = total_duration.saturating_add(e.duration_ms);
            duration_count += 1;
        }
        if e.quarantined {
            quarantined += 1;
            continue;
        }
        match &e.outcome {
            Some(outcome) => {
                completed += 1;
                let status = lower(&outcome.status);
                cancelled += u64::from(status.contains("cancel"));
                stale += u64::from(status.contains("stale"));
                let extra = e.accepted.saturating_sub(e.cache_hits + 1) + e.cache_hits;
                avoided_runs = avoided_runs.saturating_add(extra);
                avoided_ms = avoided_ms.saturating_add(e.duration_ms.saturating_mul(extra));
            }
            None => match e.status.as_str() {
                "queued" => queued += 1,
                "running" => running += 1,
                "stopping" => stopping += 1,
                _ => {}
            },
        }
    }
    let runs = entries.len() as u64;
    let active = queued + running + stopping + quarantined;
    let average_wait = total_wait.checked_div(runs).unwrap_or(0);
    let average_duration = total_duration.checked_div(duration_count).unwrap_or(0);
    json!({
        "version": 1,
        "runs": runs,
        "active": active,
        "queued": queued,
        "running": running,
        "stopping": stopping,
        "quarantined": quarantined,
        "completed": completed,
        "requests": requests,
        "accepted": accepted,
        "joined": joined,
        "cache_hits":cache_hits,
        "peak_concurrency": peak_concurrency(entries),
        "total_wait_ms": total_wait,
        "average_wait_ms": average_wait,
        "total_duration_ms": total_duration,
        "average_duration_ms": average_duration,
        "avoided_runs": avoided_runs,
        "avoided_ms": avoided_ms,
        "avoided_run_seconds": avoided_ms as f64 / 1000.0,
        "cancelled": cancelled,
        "stale": stale,
    })
}

fn show_stats(entries: &[Entry], json_output: bool) -> anyhow::Result<()> {
    let value = stats(entries);
    let n = |key: &str| value.get(key).and_then(Value::as_u64).unwrap_or(0);
    let human = format!(
        "runs: {}\nactive: {} (queued {}, running {}, stopping {}, quarantined {})\ncompleted: {}\nrequests: {}\njoined: {}\ncache_hits: {}\npeak_concurrency: {}\ntotal_wait_ms: {}\naverage_wait_ms: {}\ntotal_duration_ms: {}\naverage_duration_ms: {}\navoided_runs: {}\navoided_ms: {}\ncancelled: {}\nstale: {}\n",
        n("runs"),
        n("active"),
        n("queued"),
        n("running"),
        n("stopping"),
        n("quarantined"),
        n("completed"),
        n("requests"),
        n("joined"),
        n("cache_hits"),
        n("peak_concurrency"),
        n("total_wait_ms"),
        n("average_wait_ms"),
        n("total_duration_ms"),
        n("average_duration_ms"),
        n("avoided_runs"),
        n("avoided_ms"),
        n("cancelled"),
        n("stale"),
    );
    emit(json_output, &value, &human)
}

pub fn show(root: &Path, mode: &str, id: Option<&str>, json: bool) -> anyhow::Result<()> {
    match mode {
        "status" | "runs" => show_list(&entries(root)?, mode, json),
        "stats" => show_stats(&entries(root)?, json),
        "inspect" => show_inspect(root, id, json),
        other => anyhow::bail!("unknown report mode: {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(id: &str, created: u64, started: Option<u64>, requests: u64) -> Run {
        Run {
            id: id.into(),
            command: "check".into(),
            key: Some("secret".into()),
            created_ms: created,
            started_ms: started,
            requests,
        }
    }

    fn write(root: &Path, id: &str, run: &Run) -> std::path::PathBuf {
        let dir = root.join("runs").join(id);
        fs::create_dir_all(dir.join("accepted")).unwrap();
        fs::write(dir.join("run.json"), serde_json::to_vec(run).unwrap()).unwrap();
        dir
    }

    fn finish(dir: &Path, status: &str, ended: u64, accepted: usize) {
        fs::write(
            dir.join("result.json"),
            format!(r#"{{"status":"{status}","code":0,"ended_ms":{ended},"bytes":1}}"#),
        )
        .unwrap();
        for index in 0..accepted {
            fs::write(dir.join("accepted").join(format!("r{index}")), b"").unwrap();
        }
    }

    #[test]
    fn lists_states_without_exposing_key_and_inspects_flat_row() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write(root, "q", &run("q", 100, None, 1));
        let dir = write(root, "d", &run("d", 100, Some(200), 3));
        finish(&dir, "SUCCEEDED", 600, 3);
        let all = entries(root).unwrap();
        assert_eq!(all.len(), 2);
        let queued = all.iter().find(|e| e.run.id == "q").unwrap();
        let done = all.iter().find(|e| e.run.id == "d").unwrap();
        assert!(is_active(queued) && !is_active(done));
        let row = row(queued);
        assert_eq!(row["shareable"], true);
        assert!(row.get("key").is_none());
        assert!(!row.to_string().contains("secret"));
        assert!(row["wait_ms"].as_u64().unwrap() >= 100);
        let inspect = inspect_value(root, Some("d")).unwrap();
        assert_eq!(inspect["version"], 1);
        assert_eq!(inspect["status"], "succeeded");
        assert_eq!(inspect["accepted"], 3);
        assert_eq!(inspect["duration_ms"], 400);
        assert!(inspect.get("run").is_none() && inspect.get("outcome").is_none());
    }

    #[test]
    fn missing_receipts_after_a_crash_do_not_hide_another_runs_joins() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let lost = write(root, "lost", &run("lost", 0, None, 0));
        finish(&lost, "lost", 1, 0);
        let ok = write(root, "ok", &run("ok", 2, Some(3), 2));
        finish(&ok, "succeeded", 10, 1);
        fs::write(ok.join("accepted/replay.cache"), "").unwrap();
        let stats = stats(&entries(root).unwrap());
        assert_eq!(stats["joined"], 1);
        assert_eq!(stats["avoided_runs"], 1);
        assert_eq!(stats["cache_hits"], 1);
    }

    #[test]
    fn stats_measure_peak_durations_and_avoided_work() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        for (id, started, requests, ended, accepted) in [
            ("a", 100, 2, 500, 2),
            ("b", 200, 1, 600, 1),
            ("c", 300, 1, 700, 1),
        ] {
            let dir = write(root, id, &run(id, 0, Some(started), requests));
            finish(&dir, "succeeded", ended, accepted);
        }
        let stats = stats(&entries(root).unwrap());
        assert_eq!(stats["runs"], 3);
        assert_eq!(stats["requests"], 4);
        assert_eq!(stats["joined"], 1);
        assert_eq!(stats["accepted"], 4);
        assert_eq!(stats["peak_concurrency"], 3);
        assert_eq!(stats["total_duration_ms"], 1200);
        assert_eq!(stats["avoided_runs"], 1);
        assert_eq!(stats["avoided_ms"], 400);
    }

    #[test]
    fn quarantine_wins_over_provisional_result_and_duration_is_live() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let dir = write(root, "x", &run("x", 100, Some(200), 1));
        finish(&dir, "lost", 300, 0);
        fs::write(dir.join("quarantine"), b"").unwrap();
        let entries = entries(root).unwrap();
        assert_eq!(entries[0].status, "quarantined");
        assert!(is_active(&entries[0]));
        let live = entry(
            root,
            run(
                "live",
                now().saturating_sub(500),
                Some(now().saturating_sub(300)),
                1,
            ),
            now(),
        );
        assert!(live.duration_ms >= 250);
        assert_eq!(row(&live)["shareable"], true);
        let plain = entry(
            root,
            Run {
                key: None,
                ..run("plain", 0, Some(1), 1)
            },
            2,
        );
        assert_eq!(row(&plain)["shareable"], false);
    }
}
