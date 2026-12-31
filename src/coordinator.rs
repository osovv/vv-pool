use crate::{
    cache::{Latest, Policy},
    journal,
    model::*,
    runner,
    store::*,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::{BufRead, BufReader, ErrorKind, Write},
    os::unix::net::{UnixListener, UnixStream},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

#[derive(Serialize, Deserialize)]
pub enum Message {
    // Older coordinators must reject, not silently ignore, a forced request.
    #[serde(rename = "SubmitV2", alias = "Submit")]
    Submit {
        request: String,
        spec: Spec,
        key: Option<String>,
        policy: Option<Policy>,
    },
    Cancel(String),
    Ping,
}

struct Job {
    run: Run,
    dir: PathBuf,
    // Arguments and environment never go to disk. Drop them on admission.
    waiting: VecDeque<(String, Spec)>,
}

impl Job {
    fn new(root: &Path, spec: &Spec, key: Option<String>) -> Result<Self> {
        let id = id()?;
        let dir = root.join("runs").join(&id);
        fs::create_dir(&dir)?;
        prepare_journal(&dir)?;
        fs::create_dir(dir.join("accepted"))?;
        fs::create_dir(dir.join("readers"))?;
        // Raw arguments may include access tokens.
        let command = Path::new(&spec.argv[0])
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .filter(|c| !c.is_control())
            .take(100)
            .collect();
        let run = Run {
            id,
            command,
            key,
            created_ms: now(),
            started_ms: None,
            requests: 0,
        };
        Ok(Self {
            run,
            dir,
            waiting: VecDeque::new(),
        })
    }

    fn persist(&self) -> Result<()> {
        save(&self.dir.join("run.json"), &self.run)
    }
    fn open(&self) -> bool {
        !["closed", "cancel", "result.json", "quarantine"]
            .iter()
            .any(|f| self.dir.join(f).exists())
    }

    fn finished(&self) -> Result<bool> {
        if self.dir.join("quarantine").exists() {
            if !self.dir.join("result.json").exists() {
                failed(&self.dir, "lost")?;
            }
            return Ok(false);
        }
        if self.dir.join("result.json").exists() {
            return Ok(true);
        }
        if self.run.started_ms.is_none() || lock(&self.dir.join("slot"))?.is_none() {
            return Ok(false);
        }
        if self.dir.join("result.json").exists() {
            return Ok(true);
        }
        let intent = self.dir.join("intent");
        if intent.exists() && !runner::rebooted(&self.dir) {
            File::create(self.dir.join("quarantine"))?;
            failed(&self.dir, "lost")?;
            return Ok(false);
        }
        failed(&self.dir, "lost")?;
        Ok(true)
    }
}

struct Queue {
    root: PathBuf,
    jobs: VecDeque<Job>,
    limits: Limits,
}

impl Queue {
    fn recover(root: &Path) -> Result<Self> {
        let mut jobs = VecDeque::new();
        for entry in fs::read_dir(root.join("runs"))? {
            let dir = entry?.path();
            if !dir.join("run.json").exists() {
                continue;
            }
            if dir.join("quarantine").exists() && runner::rebooted(&dir) {
                fs::remove_file(dir.join("quarantine"))?;
            }
            if dir.join("result.json").exists() && !dir.join("quarantine").exists() {
                continue;
            }
            let run: Run = read(&dir.join("run.json"))?;
            if run.started_ms.is_none() {
                failed(&dir, "lost")?;
            } else {
                jobs.push_back(Job {
                    dir,
                    run,
                    waiting: VecDeque::new(),
                });
            }
        }
        Ok(Self {
            root: root.to_owned(),
            jobs,
            limits: limits()?,
        })
    }

    fn handle(&mut self, msg: Message) -> Result<Receipt> {
        match msg {
            Message::Ping => Ok(Receipt::Plain("ok".into())),
            Message::Cancel(id) => {
                let job = self
                    .jobs
                    .iter()
                    .find(|j| {
                        j.run.id == id
                            && !j.dir.join("result.json").exists()
                            && !j.dir.join("quarantine").exists()
                    })
                    .ok_or_else(|| anyhow::anyhow!("run is not cancellable"))?;
                let _guard = decision(&job.dir)?;
                ensure!(
                    !job.dir.join("finalizing").exists() && !job.dir.join("result.json").exists(),
                    "run has finished"
                );
                File::create(job.dir.join("cancel"))?;
                Ok(Receipt::Plain(id))
            }
            Message::Submit {
                request,
                spec,
                key,
                policy,
            } => {
                ensure!(
                    valid_id(&request) && owner_alive(&self.root, &request),
                    "request is no longer live"
                );
                let mapping = self.root.join("requests").join(format!("{request}.json"));
                if mapping.exists() {
                    return read(&mapping);
                }
                ensure!(!spec.argv.is_empty(), "missing command");
                let legacy = policy.is_none();
                let policy = policy.unwrap_or_default();
                let mut receipt = self.assign(&spec, key, &policy)?;
                if legacy {
                    receipt = Receipt::Plain(receipt.id().to_owned());
                }
                let dir = self.root.join("runs").join(receipt.id());
                // Pin before acknowledging, even if a very short command
                // finishes before this client gets to open the journal.
                match fs::hard_link(
                    self.root.join("requests").join(&request),
                    dir.join("readers").join(&request),
                ) {
                    Ok(()) => {}
                    Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e.into()),
                }
                save(&mapping, &receipt)?;
                if let Some(job) = self
                    .jobs
                    .iter_mut()
                    .find(|j| j.run.id == receipt.id() && j.run.started_ms.is_none())
                {
                    job.waiting.push_back((request, spec))
                }
                Ok(receipt)
            }
        }
    }

    fn assign(&mut self, spec: &Spec, key: Option<String>, policy: &Policy) -> Result<Receipt> {
        if let Some(key) = key.as_deref() {
            ensure!(
                key.len() == 64 && key.bytes().all(|c| c.is_ascii_hexdigit()),
                "invalid execution key"
            );
            if !policy.force
                && let Some(latest) = Latest::load(&self.root, key)
            {
                if self
                    .jobs
                    .iter()
                    .any(|j| j.run.id == latest.id && j.run.key.as_deref() == Some(key) && j.open())
                {
                    return Ok(Receipt::Joined { joined: latest.id });
                }
                if latest.matches(&self.root, key, policy, self.limits.retention) {
                    return Ok(Receipt::Cached { cached: latest.id });
                }
            }
        }
        let job = Job::new(&self.root, spec, key)?;
        // A crash between these writes can waste a hit, never resurrect one.
        Latest::replace(&self.root, &job.run, policy.ttl_ms)?;
        job.persist()?;
        let id = job.run.id.clone();
        self.jobs.push_back(job);
        Ok(Receipt::Plain(id))
    }

    fn tick(&mut self) -> Result<bool> {
        let mut gc = false;
        let mut capacity = self.limits.concurrency;
        let mut i = 0;
        while i < self.jobs.len() {
            let job = &mut self.jobs[i];
            if job.finished()? {
                self.jobs.remove(i);
                gc = true;
                continue;
            }
            if job.run.started_ms.is_some() {
                // Includes quarantines and runs recovered under a lower limit.
                capacity = capacity.saturating_sub(1);
            } else {
                job.waiting.retain(|(req, _)| owner_alive(&self.root, req));
                if job.waiting.is_empty() || job.dir.join("cancel").exists() {
                    failed(&job.dir, "cancelled")?;
                    self.jobs.remove(i);
                    continue;
                }
            }
            i += 1;
        }
        for job in self
            .jobs
            .iter_mut()
            .filter(|j| j.run.started_ms.is_none())
            .take(capacity)
        {
            job.run.started_ms = Some(now());
            job.persist()?;
            let candidates = std::mem::take(&mut job.waiting);
            // If launch is interrupted, reconcile from the inherited lock and
            // durable intent next tick. Never submit the same attempt twice.
            if runner::launch(&self.root, &job.run, candidates, self.limits.per_run).is_err() {
                File::create(job.dir.join("closed"))?;
            }
        }
        Ok(gc)
    }
}

const TIMEOUT: Duration = Duration::from_secs(30);

fn exchange(queue: &mut Queue, mut stream: UnixStream) -> Result<()> {
    // BSD can inherit O_NONBLOCK from the listener. A short read between
    // chunks must not discard a valid submission or close a client's pipe.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    let mut buf = Vec::new();
    BufReader::new(&stream).read_until(b'\n', &mut buf)?;
    if !buf.ends_with(b"\n") {
        return Ok(());
    }
    let response: std::result::Result<Receipt, String> = serde_json::from_slice(&buf)
        .map_err(|_| "invalid request".to_owned())
        .and_then(|msg| queue.handle(msg).map_err(|e| e.to_string()));
    serde_json::to_writer(&mut stream, &response)?;
    Ok(())
}

pub fn serve(root: &Path) -> Result<()> {
    let Some(_guard) = lock(&root.join("coordinator.lock"))? else {
        return Ok(());
    };
    let mut queue = Queue::recover(root)?;
    let socket = root.join(SOCKET);
    let _ = fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    let mut last = Instant::now();
    let mut clean = true;
    loop {
        if queue.tick()? || clean {
            clean = false;
            last = Instant::now();
            let _ = journal::gc(
                &root.join("runs"),
                queue.limits.retention,
                queue.limits.total,
            );
        }
        match listener.accept() {
            Ok((stream, _)) => {
                last = Instant::now();
                // A disconnected peer must not tear down other clients' queue.
                let _ = exchange(&mut queue, stream);
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionAborted
                        | ErrorKind::ConnectionReset
                        | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                if queue.jobs.iter().all(|j| j.dir.join("quarantine").exists())
                    && last.elapsed() > Duration::from_secs(3)
                {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => return Err(e.into()),
        }
    }
    let _ = fs::remove_file(socket);
    // Retry collection for fast commands whose readers were still draining
    // when the result appeared.
    let _ = journal::gc(
        &root.join("runs"),
        queue.limits.retention,
        queue.limits.total,
    );
    Ok(())
}

fn connect(root: &Path) -> Result<UnixStream> {
    let socket = root.join(SOCKET);
    if let Ok(stream) = UnixStream::connect(&socket) {
        return Ok(stream);
    }
    let started = Instant::now();
    let mut launched = false;
    loop {
        if !launched
            && let Some(_startup) = lock(&root.join("startup.lock"))?
            && let Some(guard) = lock(&root.join("coordinator.lock"))?
        {
            drop(guard);
            limits()?;
            let mut child = internal(root, "__coordinate")?.spawn()?;
            launched = true;
            thread::spawn(move || {
                let _ = child.wait();
            });
        }
        ensure!(
            started.elapsed() < Duration::from_secs(5),
            "cannot start coordinator (check home path and permissions)"
        );
        thread::sleep(Duration::from_millis(20));
        if let Ok(stream) = UnixStream::connect(&socket) {
            return Ok(stream);
        }
    }
}

pub fn send(root: &Path, msg: &Message) -> Result<Receipt> {
    let mut data = serde_json::to_vec(msg)?;
    data.push(b'\n');
    let mut stream = connect(root)?;
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    stream
        .write_all(&data)
        .map_err(|e| anyhow::anyhow!("could not send coordinator request: {e}"))?;
    let reply: std::result::Result<Receipt, String> =
        serde_json::from_reader(BufReader::new(stream))?;
    reply.map_err(anyhow::Error::msg)
}
