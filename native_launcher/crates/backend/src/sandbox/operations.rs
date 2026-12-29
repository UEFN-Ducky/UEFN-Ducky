//! Sandbox actions as journaled jobs (S6.18): one job per request key, so a retry after a
//! lost reply gets the first job instead of building twice, colliding on ports or removing
//! a replacement. The tab and MCP share one `Operations`.
//!
//! - `start` issues a job for (key, owner, resource generation, action). The same request
//!   again returns the original job; a changed request under the same key is refused.
//! - Work on one resource runs one job at a time; heavy jobs share `max_heavy` slots (the
//!   container budget's thread count). The engine is called only while a job runs.
//! - After a backend exit, `open` compares unfinished jobs with the engine's inventory:
//!   done → succeeded once, not started → interrupted (a `start` of the same request runs it
//!   again), anything else → uncertain with `refresh`. A deletion is never replayed.
//! - The last `KEEP_PER_CHAT` finished jobs per chat are kept, under `MAX_RESULT_BYTES`.

#![allow(clippy::disallowed_methods)] // sync code only (no async fn here): async callers wrap it in spawn_blocking

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::panic::AssertUnwindSafe;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::vm::{CancelReason, Engine, Generation, InventorySnapshot, JobResult, JobSpec, OperationKey, OwnerKey, VmError, VmResult};
use crate::api::privacy::scrub;

pub const KEEP_PER_CHAT: usize = 100;
/// All kept results together, outputs included.
pub const MAX_RESULT_BYTES: usize = 1 << 20;
const MAX_OUTPUT: usize = 4096;
const MAX_PROGRESS_LINES: usize = 50;
const MAX_LINE: usize = 512;

// ---------------------------------------------------------------- requests and jobs

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// Build, pull or start: creates or changes `resource`, bumping its generation.
    Run(JobSpec),
    /// Remove `resource` at exactly `generation`.
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub key: OperationKey,
    pub owner: OwnerKey,
    pub resource: String,
    /// The resource's generation the caller saw (0: it does not exist yet).
    pub generation: Generation,
    pub action: Action,
    /// Takes a heavy slot (builds, pulls).
    pub heavy: bool,
    /// Temporary objects (partial layers, build caches) released if the job fails or is
    /// cancelled and no other running job names them.
    pub temps: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Run,
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum JobState {
    Queued,
    Running,
    Succeeded,
    Failed(String),
    Cancelled,
    /// The backend stopped before the engine did it; `start` of the same request runs it.
    Interrupted,
    /// The engine shows something the journal can't explain; `refresh` looks again.
    Uncertain(String),
}

impl JobState {
    fn is_live(&self) -> bool {
        matches!(self, JobState::Queued | JobState::Running)
    }
    fn is_final(&self) -> bool {
        matches!(self, JobState::Succeeded | JobState::Failed(_) | JobState::Cancelled)
    }
    fn parts(&self) -> (&'static str, &str) {
        match self {
            JobState::Queued => ("queued", ""),
            JobState::Running => ("running", ""),
            JobState::Succeeded => ("succeeded", ""),
            JobState::Failed(d) => ("failed", d.as_str()),
            JobState::Cancelled => ("cancelled", ""),
            JobState::Interrupted => ("interrupted", ""),
            JobState::Uncertain(d) => ("uncertain", d.as_str()),
        }
    }
    fn parse(name: &str, detail: &str) -> Option<Self> {
        Some(match name {
            "queued" => JobState::Queued,
            "running" => JobState::Running,
            "succeeded" => JobState::Succeeded,
            "failed" => JobState::Failed(detail.into()),
            "cancelled" => JobState::Cancelled,
            "interrupted" => JobState::Interrupted,
            "uncertain" => JobState::Uncertain(detail.into()),
            _ => return None,
        })
    }
}

/// A finished run's output, clipped and redacted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl From<JobResult> for Outcome {
    fn from(r: JobResult) -> Self {
        // The end of the output: that is where a job says how it went.
        let text = |b: &[u8]| tail(&scrub(&String::from_utf8_lossy(b)), MAX_OUTPUT);
        Outcome { exit_code: r.exit_code, stdout: text(&r.stdout[..]), stderr: text(&r.stderr[..]) }
    }
}

/// What status, list and start answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Job {
    pub id: u64,
    pub key: OperationKey,
    pub owner: OwnerKey,
    pub resource: String,
    pub generation: Generation,
    pub kind: Kind,
    pub state: JobState,
    pub outcome: Option<Outcome>,
    pub progress: Vec<String>,
    /// The journal could not record the latest change (disk full): a backend exit now
    /// loses it.
    pub journal_error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpError {
    /// The key already names a different request.
    KeyReused,
    NotOwner,
    NotFound,
    /// The job could not be journaled, so it was not started.
    Journal(String),
    /// The chat's sandbox is being cleared ([`Operations::end_chat`]).
    Cleared,
}

impl std::fmt::Display for OpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            OpError::KeyReused => write!(f, "this request key already names a different request"),
            OpError::NotOwner => write!(f, "not the owner of this job"),
            OpError::NotFound => write!(f, "no such job"),
            OpError::Journal(e) => write!(f, "could not record the job, so it was not started: {e}"),
            OpError::Cleared => write!(f, "this sandbox is being cleared, so nothing new starts in it"),
        }
    }
}

// ---------------------------------------------------------------- journal

/// Where job transitions are kept, one JSON line each; the newest line for a job wins.
pub trait Journal: Send + Sync {
    fn append(&self, line: &str) -> io::Result<()>;
    fn load(&self) -> io::Result<Vec<String>>;
    /// Replace everything with `lines` (compaction after pruning or recovery).
    fn rewrite(&self, lines: &[String]) -> io::Result<()>;
}

pub struct FileJournal {
    path: PathBuf,
    write: Mutex<()>,
}

impl FileJournal {
    pub fn new(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        Ok(Self { path, write: Mutex::new(()) })
    }
}

impl Journal for FileJournal {
    fn append(&self, line: &str) -> io::Result<()> {
        let _one = self.write.lock().unwrap_or_else(|p| p.into_inner());
        let mut f = OpenOptions::new().create(true).append(true).open(&self.path)?;
        writeln!(f, "{line}")?;
        f.sync_data()
    }
    fn load(&self) -> io::Result<Vec<String>> {
        match fs::read_to_string(&self.path) {
            Ok(text) => Ok(text.lines().filter(|l| !l.is_empty()).map(str::to_string).collect()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }
    fn rewrite(&self, lines: &[String]) -> io::Result<()> {
        let _one = self.write.lock().unwrap_or_else(|p| p.into_inner());
        let tmp = self.path.with_extension("tmp");
        let mut text = lines.join("\n");
        text.push('\n');
        fs::write(&tmp, text)?;
        fs::rename(&tmp, &self.path)
    }
}

/// In-memory journal for tests and fixtures; `set_full` makes every write fail.
#[derive(Default)]
pub struct MemJournal {
    lines: Mutex<Vec<String>>,
    full: AtomicBool,
}

impl MemJournal {
    pub fn set_full(&self, full: bool) {
        self.full.store(full, Ordering::SeqCst);
    }
    pub fn lines(&self) -> Vec<String> {
        self.lines.lock().unwrap().clone()
    }
    fn check(&self) -> io::Result<()> {
        if self.full.load(Ordering::SeqCst) {
            return Err(io::Error::other("no space left on device"));
        }
        Ok(())
    }
}

impl Journal for MemJournal {
    fn append(&self, line: &str) -> io::Result<()> {
        self.check()?;
        self.lines.lock().unwrap().push(line.into());
        Ok(())
    }
    fn load(&self) -> io::Result<Vec<String>> {
        Ok(self.lines())
    }
    fn rewrite(&self, lines: &[String]) -> io::Result<()> {
        self.check()?;
        *self.lines.lock().unwrap() = lines.to_vec();
        Ok(())
    }
}

// ---------------------------------------------------------------- the service

struct Rec {
    id: u64,
    key: OperationKey,
    owner: OwnerKey,
    resource: String,
    generation: Generation,
    kind: Kind,
    heavy: bool,
    temps: Vec<String>,
    fp: String,
    state: JobState,
    outcome: Option<Outcome>,
    progress: VecDeque<String>,
    journal_error: Option<String>,
    cancel: bool,
    /// When it began to run, in this run of Ducky; the journal keeps no times.
    began: Option<Instant>,
}

impl Rec {
    fn snapshot(&self) -> Job {
        Job {
            id: self.id,
            key: self.key.clone(),
            owner: self.owner.clone(),
            resource: self.resource.clone(),
            generation: self.generation,
            kind: self.kind,
            state: self.state.clone(),
            outcome: self.outcome.clone(),
            progress: self.progress.iter().cloned().collect(),
            journal_error: self.journal_error.clone(),
        }
    }
    fn bytes(&self) -> usize {
        64 + self.outcome.as_ref().map_or(0, |o| o.stdout.len() + o.stderr.len())
    }
}

struct Inner {
    jobs: HashMap<u64, Rec>,
    by_key: HashMap<OperationKey, u64>,
    /// (owner, resource) pairs with a running job.
    busy: HashSet<(OwnerKey, String)>,
    heavy: usize,
    next: u64,
    keep_per_chat: usize,
    max_bytes: usize,
    /// The chats being cleared, one entry for each [`Ending`].
    ending: Vec<String>,
}

/// While it lives no new job of the chat begins ([`Operations::end_chat`]).
pub struct Ending<'a> {
    ops: &'a Operations,
    chat: String,
}

impl Drop for Ending<'_> {
    fn drop(&mut self) {
        let mut g = self.ops.lock();
        if let Some(at) = g.ending.iter().position(|chat| *chat == self.chat) {
            g.ending.swap_remove(at);
        }
    }
}

enum Admitted {
    Existing(Job),
    Go(u64),
}

pub struct Operations {
    engine: Arc<dyn Engine>,
    journal: Arc<dyn Journal>,
    max_heavy: usize,
    inner: Mutex<Inner>,
    /// Woken when a resource or heavy slot frees up, or a queued job is cancelled.
    turn: Condvar,
}

impl Operations {
    /// Load the journal and settle jobs a backend exit left unfinished.
    pub fn open(engine: Arc<dyn Engine>, journal: Arc<dyn Journal>, max_heavy: usize) -> Self {
        let mut inner = Inner {
            jobs: HashMap::new(),
            by_key: HashMap::new(),
            busy: HashSet::new(),
            heavy: 0,
            next: 1,
            keep_per_chat: KEEP_PER_CHAT,
            max_bytes: MAX_RESULT_BYTES,
            ending: Vec::new(),
        };
        for rec in journal.load().unwrap_or_default().iter().filter_map(|l| decode(l)) {
            inner.next = inner.next.max(rec.id + 1);
            // A key retried after a failure names its newest job.
            let newest = inner.by_key.get(&rec.key).map_or(rec.id, |&id| id.max(rec.id));
            inner.by_key.insert(rec.key.clone(), newest);
            inner.jobs.insert(rec.id, rec);
        }
        let ops = Self { engine, journal, max_heavy: max_heavy.max(1), inner: Mutex::new(inner), turn: Condvar::new() };
        ops.recover();
        ops
    }

    /// Run `req`, or answer the job its key already names. Blocks until the job ends,
    /// except when the key names a job already queued or running: that answers at once.
    pub fn start(&self, req: Request) -> Result<Job, OpError> {
        let action = req.action.clone();
        match self.admit(req)? {
            Admitted::Existing(job) => Ok(job),
            Admitted::Go(id) => Ok(self.execute(id, action)),
        }
    }

    pub fn status(&self, id: u64, owner: &OwnerKey) -> Result<Job, OpError> {
        let g = self.lock();
        Ok(owned(&g, id, owner)?.snapshot())
    }

    /// The chat's jobs, oldest first.
    pub fn list(&self, chat: &str) -> Vec<Job> {
        let g = self.lock();
        let mut jobs: Vec<Job> = g.jobs.values().filter(|r| r.owner.chat == chat).map(Rec::snapshot).collect();
        jobs.sort_by_key(|j| j.id);
        jobs
    }

    /// Every chat's jobs, oldest first: the Sandbox tab with no chat named. A chat whose only
    /// job failed has no row, and its job was missing from the tab.
    pub fn list_all(&self) -> Vec<Job> {
        let g = self.lock();
        let mut jobs: Vec<Job> = g.jobs.values().map(Rec::snapshot).collect();
        jobs.sort_by_key(|j| j.id);
        jobs
    }

    /// Work Ducky does itself rather than the engine (the tab's container create), journaled
    /// like a run so `list`, `status` and the tab's jobs strip show it. Answers the job at
    /// once, running; `work` runs on its own thread and its error is the job's failure.
    /// `req.key` must be new for every call: nothing replays `work` after a backend exit.
    // ponytail: no slot or cancel; the tab's create is one container, add both if it grows.
    pub fn spawn_local(&'static self, req: Request, work: impl FnOnce() -> Result<(), String> + Send + 'static) -> Result<Job, OpError> {
        let id = match self.admit(req)? {
            Admitted::Existing(job) => return Ok(job),
            Admitted::Go(id) => id,
        };
        let job = {
            let mut g = self.lock();
            let rec = g.jobs.get_mut(&id).expect("admitted");
            rec.state = JobState::Running;
            rec.began = Some(Instant::now());
            self.write(rec);
            rec.snapshot()
        };
        std::thread::spawn(move || {
            let state = match std::panic::catch_unwind(AssertUnwindSafe(work)) {
                Ok(Ok(())) => JobState::Succeeded,
                Ok(Err(why)) => JobState::Failed(scrub(&why)),
                Err(_) => JobState::Failed("the work stopped unexpectedly".into()),
            };
            self.finish(self.lock(), id, state, None);
        });
        Ok(job)
    }

    /// Stop the owner's job: a queued one never reaches the engine; a running one is
    /// cancelled in the engine by its own key, so no other job is touched.
    pub fn cancel(&self, id: u64, owner: &OwnerKey) -> Result<Job, OpError> {
        let mut g = self.lock();
        owned(&g, id, owner)?;
        let rec = g.jobs.get_mut(&id).expect("checked");
        if !rec.state.is_live() {
            return Ok(rec.snapshot());
        }
        rec.cancel = true;
        let (running, key, job) = (rec.state == JobState::Running, rec.key.clone(), rec.snapshot());
        self.turn.notify_all();
        drop(g);
        if running {
            // ponytail: an engine without cancel lets the job finish; its result still lands.
            let _ = self.engine.cancel(&key, CancelReason::ByCaller);
        }
        Ok(job)
    }

    /// `chat`'s sandbox is being cleared: cancels its jobs and waits for their end, at most `limit`.
    /// While the answer lives no new one begins: an update of several services starts each as a job
    /// of its own, and one that began after the removal left its container running. Blocks.
    pub fn end_chat(&self, chat: &str, limit: Duration) -> Ending<'_> {
        self.lock().ending.push(chat.to_string());
        let (ending, until) = (Ending { ops: self, chat: chat.to_string() }, Instant::now() + limit);
        loop {
            let live: Vec<Job> = self.list(chat).into_iter().filter(|job| job.state.is_live()).collect();
            if live.is_empty() || Instant::now() >= until {
                return ending;
            }
            // Asked again each second: a run that was only beginning did not hear the first one.
            for job in live {
                let _ = self.cancel(job.id, &job.owner);
            }
            drop(self.turn.wait_timeout(self.lock(), Duration::from_secs(1)));
        }
    }

    /// Look at the engine again for an interrupted or uncertain job. Never runs anything.
    pub fn refresh(&self, id: u64, owner: &OwnerKey) -> Result<Job, OpError> {
        owned(&self.lock(), id, owner)?;
        self.reconcile(&[id]);
        self.status(id, owner)
    }

    /// One progress line for a live job, redacted and clipped; the last
    /// `MAX_PROGRESS_LINES` are kept.
    pub fn report(&self, id: u64, owner: &OwnerKey, line: &str) -> Result<(), OpError> {
        let mut g = self.lock();
        owned(&g, id, owner)?;
        let rec = g.jobs.get_mut(&id).expect("checked");
        if rec.state.is_live() {
            rec.progress.push_back(clip(&scrub(line), MAX_LINE));
            while rec.progress.len() > MAX_PROGRESS_LINES {
                rec.progress.pop_front();
            }
        }
        Ok(())
    }

    // ------------------------------------------------------------ internals

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn write(&self, rec: &mut Rec) {
        rec.journal_error = self.journal.append(&encode(rec)).err().map(|e| e.to_string());
    }

    fn admit(&self, req: Request) -> Result<Admitted, OpError> {
        let fp = fingerprint(&req);
        let mut g = self.lock();
        let cleared = g.ending.contains(&req.owner.chat);
        if let Some(&id) = g.by_key.get(&req.key) {
            let rec = g.jobs.get_mut(&id).expect("indexed");
            if rec.fp != fp {
                return Err(OpError::KeyReused);
            }
            // A failed run is tried again as a new job (the failed one stays as it ended):
            // its own hint says "call the action again", and answering the old failure
            // forever left only a new name to get past it. Active and succeeded jobs dedupe.
            if !(matches!(rec.state, JobState::Failed(_)) && rec.kind == Kind::Run) {
                // Only a run recovery proved never happened goes again.
                if !(rec.state == JobState::Interrupted && rec.kind == Kind::Run) {
                    return Ok(Admitted::Existing(rec.snapshot()));
                }
                if cleared {
                    return Err(OpError::Cleared);
                }
                rec.state = JobState::Queued;
                rec.cancel = false;
                self.write(rec);
                super::notices::job_started(&rec.owner.chat, &rec.owner.sandbox);
                return Ok(Admitted::Go(id));
            }
        }
        if cleared {
            return Err(OpError::Cleared);
        }
        let id = g.next;
        let rec = Rec {
            id,
            key: req.key.clone(),
            owner: req.owner,
            resource: req.resource,
            generation: req.generation,
            kind: match req.action {
                Action::Run(_) => Kind::Run,
                Action::Delete => Kind::Delete,
            },
            heavy: req.heavy,
            temps: req.temps,
            fp,
            state: JobState::Queued,
            outcome: None,
            progress: VecDeque::new(),
            journal_error: None,
            cancel: false,
            began: None,
        };
        // Unjournaled work could run twice after an exit: refuse it instead.
        self.journal.append(&encode(&rec)).map_err(|e| OpError::Journal(e.to_string()))?;
        super::notices::job_started(&rec.owner.chat, &rec.owner.sandbox);
        g.next += 1;
        g.by_key.insert(req.key, id);
        g.jobs.insert(id, rec);
        Ok(Admitted::Go(id))
    }

    fn execute(&self, id: u64, action: Action) -> Job {
        let mut g = self.lock();
        loop {
            let rec = &g.jobs[&id];
            if rec.cancel {
                return self.finish(g, id, JobState::Cancelled, None);
            }
            let slot = (rec.owner.clone(), rec.resource.clone());
            let heavy = rec.heavy;
            if g.busy.contains(&slot) || (heavy && g.heavy >= self.max_heavy) {
                g = self.turn.wait(g).unwrap_or_else(|p| p.into_inner());
                continue;
            }
            g.busy.insert(slot.clone());
            if heavy {
                g.heavy += 1;
            }
            let rec = g.jobs.get_mut(&id).expect("live");
            rec.state = JobState::Running;
            rec.began = Some(Instant::now());
            self.write(rec);
            let (key, owner, gen) = (rec.key.clone(), rec.owner.clone(), rec.generation);
            drop(g);
            note(&key, &owner, &slot.1, gen, "started", End::default());

            let out = std::panic::catch_unwind(AssertUnwindSafe(|| match &action {
                Action::Run(job) => self.engine.run(&key, &owner, job).map(Some),
                Action::Delete => self.engine.delete(&key, &owner, &slot.1, gen).map(|()| None),
            }));
            let (state, outcome) = match out {
                // A step that ran but answered non-zero (Podman's 125 "image not known") changed
                // nothing: failed, with Podman's last words, never "succeeded".
                Ok(Ok(Some(result))) if result.exit_code != 0 => {
                    let outcome = Outcome::from(result);
                    // The line that says what failed: never a Go stack trace's last frame
                    // (`runtime/asm_amd64.s:1771` hid kubeadm's reason on every Mac cluster start).
                    let said = super::vm::said::telling_line(&outcome.stderr).unwrap_or("no message").to_string();
                    // A lost VM user session gets its fix, not conmon's or crun's words.
                    let said = if super::vm::windows::session_lost(&outcome.stderr) { super::vm::windows::SESSION_DOWN.to_string() } else { said };
                    (JobState::Failed(format!("exit code {}: {said}", outcome.exit_code)), Some(outcome))
                }
                Ok(Ok(result)) => (JobState::Succeeded, result.map(Outcome::from)),
                Ok(Err(VmError::Cancelled(_))) => (JobState::Cancelled, None),
                Ok(Err(e)) => (JobState::Failed(scrub(&e.to_string())), None),
                Err(_) => (JobState::Failed("the engine stopped while running this job".into()), None),
            };

            let mut g = self.lock();
            g.busy.remove(&slot);
            if heavy {
                g.heavy -= 1;
            }
            return self.finish(g, id, state, outcome);
        }
    }

    fn finish(&self, mut g: MutexGuard<'_, Inner>, id: u64, state: JobState, outcome: Option<Outcome>) -> Job {
        let release: Vec<String> = if matches!(state, JobState::Cancelled | JobState::Failed(_)) {
            let temps = g.jobs[&id].temps.clone();
            temps
                .into_iter()
                .filter(|t| !g.jobs.values().any(|o| o.id != id && o.state.is_live() && o.temps.contains(t)))
                .collect()
        } else {
            Vec::new()
        };
        let rec = g.jobs.get_mut(&id).expect("live");
        rec.state = state;
        rec.outcome = outcome;
        self.write(rec);
        let job = rec.snapshot();
        let generation = rec.generation;
        let seconds = rec.began.map_or(0.0, |at| at.elapsed().as_secs_f64());
        self.prune(&mut g);
        self.turn.notify_all();
        drop(g);
        let ended = match &job.state {
            JobState::Succeeded => "done".to_string(),
            JobState::Failed(why) | JobState::Uncertain(why) => format!("failed: {why}"),
            JobState::Cancelled => "cancelled".to_string(),
            other => format!("{other:?}").to_lowercase(),
        };
        note(&job.key, &job.owner, &job.resource, generation, &ended, End::of(&job));
        super::notices::job_ended(&job, verb_of(&job.key.0), seconds);
        self.release_temps(&job, &release);
        // A service job (the Compose page's apply or a service button) changed containers: the
        // rows and the agents' reads show it now. Outside the lock; a no-op before the inventory exists.
        super::inventory::services_changed();
        job
    }

    // ponytail: a job admitted between the reference check and the delete could still
    // name a released temp; a per-temp lease closes that if it shows up.
    fn release_temps(&self, job: &Job, names: &[String]) {
        if names.is_empty() {
            return;
        }
        let Ok(inv) = self.engine.inventory() else { return };
        for name in names {
            if let Some(r) = inv.resources.iter().find(|r| r.owner == job.owner && &r.name == name) {
                let op = OperationKey(format!("{}#temp:{name}", job.key.0));
                let _ = self.engine.delete(&op, &job.owner, name, r.generation);
            }
        }
    }

    fn recover(&self) {
        let mut g = self.lock();
        let open: Vec<u64> = g.jobs.values().filter(|r| r.state.is_live()).map(|r| r.id).collect();
        for id in &open {
            g.jobs.get_mut(id).expect("listed").state = JobState::Interrupted;
        }
        drop(g);
        if !open.is_empty() {
            self.reconcile(&open);
        }
        let mut g = self.lock();
        self.prune(&mut g);
        let _ = self.journal.rewrite(&lines(&g));
    }

    fn reconcile(&self, ids: &[u64]) {
        let inv = self.engine.inventory(); // never wakes a sleeping engine
        let mut g = self.lock();
        for id in ids {
            let Some(rec) = g.jobs.get_mut(id) else { continue };
            if !matches!(rec.state, JobState::Interrupted | JobState::Uncertain(_)) {
                continue;
            }
            rec.state = settle(rec, &inv);
            self.write(rec);
        }
    }

    fn prune(&self, g: &mut Inner) {
        let mut done: Vec<(u64, String, usize)> =
            g.jobs.values().filter(|r| r.state.is_final()).map(|r| (r.id, r.owner.chat.clone(), r.bytes())).collect();
        done.sort_by_key(|d| std::cmp::Reverse(d.0));
        let (mut per_chat, mut total, mut gone) = (HashMap::<String, usize>::new(), 0, Vec::new());
        for (id, chat, bytes) in done {
            let n = per_chat.entry(chat).or_default();
            *n += 1;
            if *n > g.keep_per_chat || total + bytes > g.max_bytes {
                gone.push(id);
            } else {
                total += bytes;
            }
        }
        if gone.is_empty() {
            return;
        }
        for id in gone {
            if let Some(rec) = g.jobs.remove(&id) {
                g.by_key.remove(&rec.key);
            }
        }
        let _ = self.journal.rewrite(&lines(g));
    }
}

fn owned<'a>(g: &'a Inner, id: u64, owner: &OwnerKey) -> Result<&'a Rec, OpError> {
    let rec = g.jobs.get(&id).ok_or(OpError::NotFound)?;
    if &rec.owner != owner {
        return Err(OpError::NotOwner);
    }
    Ok(rec)
}

/// What an unfinished job became, judged from the engine's inventory.
fn settle(rec: &Rec, inv: &VmResult<InventorySnapshot>) -> JobState {
    let inv = match inv {
        Ok(inv) => inv,
        Err(e) => return JobState::Uncertain(format!("the engine could not be read ({}); refresh to look again", scrub(&e.to_string()))),
    };
    let found = inv.resources.iter().find(|r| r.owner == rec.owner && r.name == rec.resource);
    match (rec.kind, found) {
        (Kind::Run, Some(r)) if r.generation > rec.generation => JobState::Succeeded,
        (Kind::Run, None) => JobState::Interrupted,
        (Kind::Run, Some(_)) => {
            JobState::Uncertain(format!("{} is there but unchanged; refresh, or start it again with a new request", rec.resource))
        }
        (Kind::Delete, None) => JobState::Succeeded,
        (Kind::Delete, Some(r)) if r.generation == rec.generation => {
            JobState::Uncertain(format!("{} is still there; refresh, or delete it again with a new request", rec.resource))
        }
        (Kind::Delete, Some(_)) => JobState::Failed(format!("{} was replaced by a newer one, which was left alone", rec.resource)),
    }
}

fn fingerprint(r: &Request) -> String {
    let mut h = Sha256::new();
    h.update(format!("{:?}|{:?}|{}|{}|{:?}|{}|{:?}", r.key, r.owner, r.resource, r.generation.0, r.action, r.heavy, r.temps));
    format!("{:x}", h.finalize())
}

/// The last `max` bytes of `s`, from a whole character on.
fn tail(s: &str, max: usize) -> String {
    let mut start = s.len().saturating_sub(max);
    while !s.is_char_boundary(start) {
        start += 1;
    }
    s[start..].into()
}

fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.into();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    s[..end].into()
}

fn lines(g: &Inner) -> Vec<String> {
    let mut recs: Vec<&Rec> = g.jobs.values().collect();
    recs.sort_by_key(|r| r.id);
    recs.into_iter().map(encode).collect()
}

fn encode(r: &Rec) -> String {
    let (state, detail) = r.state.parts();
    json!({
        "id": r.id,
        "key": r.key.0,
        "chat": r.owner.chat,
        "sandbox": r.owner.sandbox,
        "resource": r.resource,
        "gen": r.generation.0,
        "kind": if r.kind == Kind::Run { "run" } else { "delete" },
        "heavy": r.heavy,
        "temps": r.temps,
        "fp": r.fp,
        "state": state,
        "detail": detail,
        "outcome": r.outcome.as_ref().map(|o| json!({"exit": o.exit_code, "stdout": o.stdout, "stderr": o.stderr})),
    })
    .to_string()
}

fn decode(line: &str) -> Option<Rec> {
    let v: Value = serde_json::from_str(line).ok()?;
    let s = |k: &str| v[k].as_str().map(str::to_string);
    let text = |o: &Value, k: &str| o[k].as_str().unwrap_or("").to_string();
    Some(Rec {
        id: v["id"].as_u64()?,
        key: OperationKey(s("key")?),
        owner: OwnerKey::new(s("chat")?, s("sandbox")?),
        resource: s("resource")?,
        generation: Generation(v["gen"].as_u64()?),
        kind: match v["kind"].as_str()? {
            "run" => Kind::Run,
            "delete" => Kind::Delete,
            _ => return None,
        },
        heavy: v["heavy"].as_bool().unwrap_or(false),
        temps: v["temps"].as_array().map(|a| a.iter().filter_map(|t| t.as_str().map(str::to_string)).collect()).unwrap_or_default(),
        fp: s("fp")?,
        state: JobState::parse(v["state"].as_str()?, v["detail"].as_str().unwrap_or(""))?,
        outcome: v.get("outcome").filter(|o| o.is_object()).map(|o| Outcome {
            exit_code: o["exit"].as_i64().unwrap_or(-1) as i32,
            stdout: text(o, "stdout"),
            stderr: text(o, "stderr"),
        }),
        progress: VecDeque::new(),
        journal_error: None,
        cancel: false,
        began: None,
    })
}

/// The action a job's key names: `up/<chat>/shop/web@0` is `up`, an agent's
/// `agent:restart:api:3` is `restart`, and its `agent:<revision>` a change it previewed.
fn verb_of(key: &str) -> &str {
    let head = key.split('/').next().unwrap_or_default();
    match key.strip_prefix("agent:") {
        Some(rest) => rest.split_once(':').map_or("change", |(verb, _)| verb),
        None => head,
    }
}

/// How a job ended, for its row: Diagnose reads `ok`, the reason its words name and the exit
/// code. A start, a cancel someone asked for and an uncertain end carry no `ok`, so none of
/// them is called a failure.
#[derive(Default)]
struct End {
    ok: Option<bool>,
    reason: Option<super::events::Reason>,
    exit_code: Option<i64>,
}

impl End {
    fn of(job: &Job) -> Self {
        match &job.state {
            JobState::Succeeded => End { ok: Some(true), ..End::default() },
            JobState::Failed(why) => End {
                ok: Some(false),
                reason: super::events::reason_in(why),
                exit_code: job.outcome.as_ref().map(|o| i64::from(o.exit_code)),
            },
            _ => End::default(),
        }
    }
}

/// A job's start or end on its service's timeline (`sandbox_timeline`): the engine's own
/// events are about containers, and a build or pull cancelled before one exists left none.
fn note(key: &OperationKey, owner: &OwnerKey, resource: &str, generation: Generation, what: &str, end: End) {
    use super::events::{store, Draft, Kind};
    let verb = verb_of(&key.0);
    let draft = Draft {
        service: resource.into(),
        kind: Kind::Operation,
        generation: generation.0,
        action: verb.into(),
        op_id: Some(key.0.clone()),
        ok: end.ok,
        reason: end.reason,
        exit_code: end.exit_code,
        detail: json!(format!("{verb} {what}")),
        ..Draft::default()
    };
    store().append(&owner.chat, &owner.sandbox, draft);
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::vm::{Capacity, Commands, EngineState, Health, Installer, Recovery, ResourceRef, Services, Storage};
    use std::time::Duration;

    #[test]
    fn a_long_output_keeps_its_end() {
        let long = format!("first line\n{}\nerror: the last line", "é".repeat(MAX_OUTPUT));
        let kept = Outcome::from(JobResult { exit_code: 1, stdout: long.into_bytes(), stderr: b"short".to_vec() });
        assert!(kept.stdout.len() <= MAX_OUTPUT && kept.stdout.ends_with("error: the last line") && !kept.stdout.contains("first line"));
        assert_eq!(kept.stderr, "short");
    }

    // A fixture engine: runs create or bump the resource named by args[0]; `block` holds
    // runs (a slow pull) until unblocked or cancelled by their own key.
    #[derive(Default)]
    struct TS {
        resources: Vec<ResourceRef>,
        runs: u32,
        entered: u32,
        deletes: Vec<String>,
        block: bool,
        cancelled: HashSet<String>,
        fill: Option<Arc<MemJournal>>,
        /// A step that runs and answers this exit code (Podman's 125), changing nothing.
        fails_with: Option<i32>,
        /// What that failing step says (default: Podman's "image not known").
        says: Option<&'static str>,
    }

    #[derive(Default)]
    struct TestEngine {
        s: Mutex<TS>,
        cv: Condvar,
    }

    impl TestEngine {
        fn with(f: impl FnOnce(&mut TS)) -> Arc<Self> {
            let e = Self::default();
            f(&mut e.s.lock().unwrap());
            Arc::new(e)
        }
        fn s(&self) -> MutexGuard<'_, TS> {
            self.s.lock().unwrap()
        }
        fn wait_entered(&self, n: u32) {
            let (s, late) = self.cv.wait_timeout_while(self.s(), Duration::from_secs(30), |s| s.entered < n).unwrap();
            assert!(!late.timed_out(), "{} of {n} jobs began in 30 s", s.entered);
        }
        fn unblock(&self) {
            self.s().block = false;
            self.cv.notify_all();
        }
    }

    impl Commands for TestEngine {
        fn run(&self, op: &OperationKey, owner: &OwnerKey, job: &JobSpec) -> VmResult<JobResult> {
            let mut s = self.s();
            s.runs += 1;
            s.entered += 1;
            self.cv.notify_all();
            while s.block && !s.cancelled.contains(&op.0) {
                s = self.cv.wait(s).unwrap();
            }
            if s.cancelled.remove(&op.0) {
                return Err(VmError::Cancelled(CancelReason::ByCaller));
            }
            if let Some(j) = &s.fill {
                j.set_full(true);
            }
            if let Some(code) = s.fails_with {
                let said = s.says.unwrap_or("Error: sha256:f0425016: image not known\n");
                return Ok(JobResult { exit_code: code, stdout: Vec::new(), stderr: said.as_bytes().to_vec() });
            }
            let name = job.args[0].clone();
            match s.resources.iter_mut().find(|r| &r.owner == owner && r.name == name) {
                Some(r) => r.generation.0 += 1,
                None => s.resources.push(ResourceRef { owner: owner.clone(), name, generation: Generation(1) }),
            }
            Ok(JobResult { exit_code: 0, stdout: b"started token=abc123secret".to_vec(), stderr: Vec::new() })
        }
        fn cancel(&self, op: &OperationKey, _: CancelReason) -> VmResult<()> {
            self.s().cancelled.insert(op.0.clone());
            self.cv.notify_all();
            Ok(())
        }
    }

    impl Health for TestEngine {
        fn state(&self) -> EngineState {
            EngineState::Ready
        }
    }

    impl Storage for TestEngine {
        fn inventory(&self) -> VmResult<InventorySnapshot> {
            Ok(InventorySnapshot { state: EngineState::Ready, resources: self.s().resources.clone() })
        }
        fn delete(&self, _: &OperationKey, owner: &OwnerKey, name: &str, expected: Generation) -> VmResult<()> {
            let mut s = self.s();
            let i = s.resources.iter().position(|r| &r.owner == owner && r.name == name).ok_or(VmError::NotFound { name: name.into() })?;
            if s.resources[i].generation != expected {
                return Err(VmError::RevisionConflict { expected, actual: s.resources[i].generation });
            }
            s.resources.remove(i);
            s.deletes.push(name.into());
            Ok(())
        }
    }

    impl Capacity for TestEngine {}
    impl Services for TestEngine {}
    impl Recovery for TestEngine {}
    impl Installer for TestEngine {}

    fn owner() -> OwnerKey {
        OwnerKey::new("chat-1", "box-1")
    }

    fn res(name: &str, gen: u64) -> ResourceRef {
        ResourceRef { owner: owner(), name: name.into(), generation: Generation(gen) }
    }

    fn run_req(key: &str, resource: &str) -> Request {
        Request {
            key: OperationKey(key.into()),
            owner: owner(),
            resource: resource.into(),
            generation: Generation(0),
            action: Action::Run(JobSpec {
                program: "start".into(),
                args: vec![resource.into()],
                cwd: None,
                env: Vec::new(),
                timeout: Duration::from_secs(60),
            }),
            heavy: true,
            temps: Vec::new(),
        }
    }

    fn del_req(key: &str, resource: &str, gen: u64) -> Request {
        Request { generation: Generation(gen), action: Action::Delete, heavy: false, ..run_req(key, resource) }
    }

    fn open(engine: &Arc<TestEngine>, journal: &Arc<MemJournal>, heavy: usize) -> Arc<Operations> {
        Arc::new(Operations::open(engine.clone(), journal.clone(), heavy))
    }

    fn id_of(ops: &Operations, key: &str) -> u64 {
        let began = std::time::Instant::now();
        loop {
            if let Some(j) = ops.list_all().into_iter().find(|j| j.key.0 == key) {
                return j.id;
            }
            assert!(began.elapsed() < Duration::from_secs(30), "no job {key} in 30 s");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn assert_released(ops: &Operations) {
        let g = ops.lock();
        assert_eq!(g.heavy, 0);
        assert!(g.busy.is_empty());
    }

    #[test]
    fn a_step_that_exits_non_zero_is_a_failed_job() {
        let engine = TestEngine::with(|s| s.fails_with = Some(125));
        let ops = open(&engine, &Arc::new(MemJournal::default()), 2);
        let job = ops.start(run_req("k1", "web2")).unwrap();
        assert_eq!(job.state, JobState::Failed("exit code 125: Error: sha256:f0425016: image not known".into()));
        assert_eq!(job.outcome.as_ref().map(|o| o.exit_code), Some(125), "the outcome is kept");
        assert!(engine.s().resources.is_empty(), "nothing was made");
        assert_released(&ops);
        // The same request again (after the VM woke, say) runs as a new job; the failure stays.
        engine.s().fails_with = None;
        let again = ops.start(run_req("k1", "web2")).unwrap();
        assert_ne!(again.id, job.id, "a new job, not the old failure");
        assert_eq!(again.state, JobState::Succeeded);
        assert!(matches!(ops.status(job.id, &owner()).unwrap().state, JobState::Failed(_)));
        assert_eq!(ops.start(run_req("k1", "web2")).unwrap().id, again.id, "a succeeded job still dedupes");
        let reopened = Operations::open(engine.clone(), ops.journal.clone(), 2);
        assert_eq!(reopened.start(run_req("k1", "web2")).unwrap().id, again.id, "after a restart the key names its newest job");
    }

    #[test]
    fn local_work_is_a_job_that_answers_at_once_and_keeps_its_failure() {
        let engine = TestEngine::with(|_| {});
        let journal = Arc::new(MemJournal::default());
        let ops: &'static Operations = Box::leak(Box::new(Operations::open(engine.clone(), journal.clone(), 2)));
        let (go, wait) = std::sync::mpsc::channel::<()>();
        let job = ops
            .spawn_local(run_req("tab-1", "web"), move || {
                let _ = wait.recv();
                Err("port 8080 is in use".into())
            })
            .unwrap();
        assert_eq!(job.state, JobState::Running, "answered before the work ends");
        assert_eq!(ops.list_all().iter().map(|j| j.id).collect::<Vec<_>>(), [job.id]);
        go.send(()).unwrap();
        let began = std::time::Instant::now();
        let done = loop {
            let now = ops.status(job.id, &job.owner).unwrap();
            if now.state != JobState::Running {
                break now;
            }
            assert!(began.elapsed() < Duration::from_secs(30), "the job still ran after 30 s");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(done.state, JobState::Failed("port 8080 is in use".into()));
        assert_eq!(engine.s().runs, 0, "the engine never ran it");
        assert!(journal.lines().last().unwrap().contains("failed"), "the failure is journaled");
    }

    #[test]
    fn start_twice_during_a_slow_pull_is_one_job_and_one_container() {
        let engine = TestEngine::with(|s| s.block = true);
        let journal = Arc::new(MemJournal::default());
        let ops = open(&engine, &journal, 2);
        let first = {
            let ops = ops.clone();
            std::thread::spawn(move || ops.start(run_req("k1", "web")))
        };
        engine.wait_entered(1);
        let again = ops.start(run_req("k1", "web")).unwrap();
        assert_eq!(again.state, JobState::Running);
        engine.unblock();
        let done = first.join().unwrap().unwrap();
        assert_eq!((done.id, done.state), (again.id, JobState::Succeeded));
        assert_eq!(engine.s().runs, 1);
        assert_eq!(engine.s().resources.len(), 1);
        assert_eq!(ops.list("chat-1").len(), 1);
        assert_released(&ops);
    }

    #[test]
    fn a_retry_after_a_lost_reply_gets_the_first_answer() {
        let engine = TestEngine::with(|_| {});
        let ops = open(&engine, &Arc::new(MemJournal::default()), 2);
        let a = ops.start(run_req("k1", "web")).unwrap();
        let b = ops.start(run_req("k1", "web")).unwrap();
        assert_eq!(a, b);
        assert_eq!(engine.s().runs, 1);
        assert!(!a.outcome.unwrap().stdout.contains("abc123secret"));
    }

    #[test]
    fn simultaneous_retries_call_the_engine_once() {
        let engine = TestEngine::with(|_| {});
        let ops = open(&engine, &Arc::new(MemJournal::default()), 4);
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let ops = ops.clone();
                std::thread::spawn(move || ops.start(run_req("k1", "web")).unwrap().id)
            })
            .collect();
        let ids: HashSet<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        assert_eq!(ids.len(), 1);
        assert_eq!(engine.s().runs, 1);
    }

    #[test]
    fn a_changed_request_under_the_same_key_is_refused() {
        let engine = TestEngine::with(|_| {});
        let ops = open(&engine, &Arc::new(MemJournal::default()), 2);
        ops.start(run_req("k1", "web")).unwrap();
        assert_eq!(ops.start(run_req("k1", "db")), Err(OpError::KeyReused));
        assert_eq!(engine.s().runs, 1);
    }

    #[test]
    fn a_second_user_cannot_read_cancel_refresh_or_reuse_a_job() {
        let engine = TestEngine::with(|_| {});
        let ops = open(&engine, &Arc::new(MemJournal::default()), 2);
        let job = ops.start(run_req("k1", "web")).unwrap();
        let other = OwnerKey::new("chat-2", "box-9");
        assert_eq!(ops.status(job.id, &other), Err(OpError::NotOwner));
        assert_eq!(ops.cancel(job.id, &other), Err(OpError::NotOwner));
        assert_eq!(ops.refresh(job.id, &other), Err(OpError::NotOwner));
        assert_eq!(ops.report(job.id, &other, "x"), Err(OpError::NotOwner));
        assert_eq!(ops.start(Request { owner: other, ..run_req("k1", "web") }), Err(OpError::KeyReused));
        assert!(ops.list("chat-2").is_empty());
        assert_eq!(engine.s().runs, 1);
    }

    #[test]
    fn exit_before_the_engine_commits_runs_the_retry_once() {
        let engine = TestEngine::with(|_| {});
        let journal = Arc::new(MemJournal::default());
        let ops = open(&engine, &journal, 2);
        let Admitted::Go(id) = ops.admit(run_req("k1", "web")).unwrap() else { panic!("new job") };
        drop(ops); // the backend exits before calling the engine

        let ops = open(&engine, &journal, 2);
        assert_eq!(ops.status(id, &owner()).unwrap().state, JobState::Interrupted);
        assert_eq!(engine.s().runs, 0, "recovery itself runs nothing");
        let job = ops.start(run_req("k1", "web")).unwrap();
        assert_eq!((job.id, job.state), (id, JobState::Succeeded));
        ops.start(run_req("k1", "web")).unwrap();
        assert_eq!(engine.s().runs, 1);
    }

    #[test]
    fn exit_after_the_engine_commits_completes_once_without_running_again() {
        let engine = TestEngine::with(|_| {});
        let journal = Arc::new(MemJournal::default());
        let ops = open(&engine, &journal, 2);
        let req = run_req("k1", "web");
        let Admitted::Go(id) = ops.admit(req.clone()).unwrap() else { panic!("new job") };
        let Action::Run(spec) = &req.action else { unreachable!() };
        engine.run(&req.key, &req.owner, spec).unwrap(); // committed, reply lost
        drop(ops);

        let ops = open(&engine, &journal, 2);
        assert_eq!(ops.status(id, &owner()).unwrap().state, JobState::Succeeded);
        assert_eq!(ops.start(req).unwrap().state, JobState::Succeeded);
        assert_eq!(engine.s().runs, 1);
        assert_eq!(journal.lines().len(), 1, "compacted to one line per job");
    }

    #[test]
    fn an_interrupted_delete_is_never_replayed_and_spares_a_replacement() {
        // Still there: uncertain, and neither a retry nor a refresh deletes it.
        let engine = TestEngine::with(|s| s.resources = vec![res("web", 1)]);
        let journal = Arc::new(MemJournal::default());
        let ops = open(&engine, &journal, 2);
        let Admitted::Go(id) = ops.admit(del_req("d1", "web", 1)).unwrap() else { panic!("new job") };
        drop(ops);
        let ops = open(&engine, &journal, 2);
        assert!(matches!(ops.status(id, &owner()).unwrap().state, JobState::Uncertain(_)));
        assert!(matches!(ops.start(del_req("d1", "web", 1)).unwrap().state, JobState::Uncertain(_)));
        assert!(matches!(ops.refresh(id, &owner()).unwrap().state, JobState::Uncertain(_)));
        assert!(engine.s().deletes.is_empty());

        // Gone: the delete completed before the exit.
        engine.s().resources.clear();
        assert_eq!(ops.refresh(id, &owner()).unwrap().state, JobState::Succeeded);

        // Replaced by a newer generation: the replacement is left alone.
        let engine = TestEngine::with(|s| s.resources = vec![res("web", 1)]);
        let journal = Arc::new(MemJournal::default());
        let ops = open(&engine, &journal, 2);
        let Admitted::Go(id) = ops.admit(del_req("d1", "web", 1)).unwrap() else { panic!("new job") };
        drop(ops);
        engine.s().resources = vec![res("web", 2)];
        let ops = open(&engine, &journal, 2);
        assert!(matches!(ops.status(id, &owner()).unwrap().state, JobState::Failed(_)));
        assert_eq!(engine.s().resources, vec![res("web", 2)]);
        assert!(engine.s().deletes.is_empty());
    }

    #[test]
    fn a_clear_ends_the_chats_jobs_and_lets_no_new_one_begin() {
        let engine = TestEngine::with(|s| s.block = true);
        let ops = open(&engine, &Arc::new(MemJournal::default()), 2);
        let web = {
            let ops = ops.clone();
            std::thread::spawn(move || ops.start(run_req("t/web", "web")).unwrap())
        };
        engine.wait_entered(1);
        let ending = ops.end_chat("chat-1", Duration::from_secs(30));
        assert_eq!(web.join().unwrap().state, JobState::Cancelled);
        // The next service of the same update.
        assert_eq!(ops.start(run_req("t/api", "api")), Err(OpError::Cleared));
        assert_eq!(ops.start(run_req("t/web", "web")).unwrap().state, JobState::Cancelled, "what ended still answers");
        engine.unblock();
        let other = OwnerKey::new("chat-2", "box-2");
        assert_eq!(ops.start(Request { owner: other, ..run_req("o/web", "web") }).unwrap().state, JobState::Succeeded);
        drop(ending);
        assert_eq!(ops.start(run_req("t/api", "api")).unwrap().state, JobState::Succeeded);
        assert_released(&ops);
    }

    #[test]
    fn cancel_during_transfer_stops_only_that_job_and_releases_unshared_temps() {
        let engine = TestEngine::with(|s| {
            s.block = true;
            s.resources = vec![res("layer-a", 1), res("layer-b", 1)];
        });
        let ops = open(&engine, &Arc::new(MemJournal::default()), 2);
        let spawn = |req: Request| {
            let ops = ops.clone();
            std::thread::spawn(move || ops.start(req).unwrap())
        };
        let one = spawn(Request { temps: vec!["layer-a".into(), "layer-b".into()], ..run_req("j1", "web") });
        let two = spawn(Request { temps: vec!["layer-a".into()], ..run_req("j2", "db") });
        engine.wait_entered(2);

        let id1 = id_of(&ops, "j1");
        ops.cancel(id1, &owner()).unwrap();
        assert_eq!(one.join().unwrap().state, JobState::Cancelled);
        assert_eq!(engine.s().deletes, vec!["layer-b".to_string()], "layer-a is still used by j2");

        engine.unblock();
        assert_eq!(two.join().unwrap().state, JobState::Succeeded);
        assert_released(&ops);
        assert_eq!(ops.start(run_req("j3", "web")).unwrap().state, JobState::Succeeded);
    }

    #[test]
    fn heavy_jobs_wait_for_a_slot_and_a_queued_cancel_never_reaches_the_engine() {
        let engine = TestEngine::with(|s| s.block = true);
        let ops = open(&engine, &Arc::new(MemJournal::default()), 1);
        let one = {
            let ops = ops.clone();
            std::thread::spawn(move || ops.start(run_req("j1", "web")).unwrap())
        };
        engine.wait_entered(1);
        let two = {
            let ops = ops.clone();
            std::thread::spawn(move || ops.start(run_req("j2", "db")).unwrap())
        };
        let id2 = id_of(&ops, "j2");
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(ops.status(id2, &owner()).unwrap().state, JobState::Queued);
        ops.cancel(id2, &owner()).unwrap();
        assert_eq!(two.join().unwrap().state, JobState::Cancelled);
        engine.unblock();
        assert_eq!(one.join().unwrap().state, JobState::Succeeded);
        assert_eq!(engine.s().runs, 1);
        assert_released(&ops);
    }

    #[test]
    fn one_resource_runs_one_job_at_a_time() {
        let engine = TestEngine::with(|s| s.block = true);
        let ops = open(&engine, &Arc::new(MemJournal::default()), 4);
        let spawn = |req: Request| {
            let ops = ops.clone();
            std::thread::spawn(move || ops.start(req).unwrap())
        };
        let one = spawn(run_req("j1", "web"));
        engine.wait_entered(1);
        let two = spawn(Request { heavy: false, ..run_req("j2", "web") });
        let id2 = id_of(&ops, "j2");
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(engine.s().entered, 1);
        assert_eq!(ops.status(id2, &owner()).unwrap().state, JobState::Queued);
        engine.unblock();
        one.join().unwrap();
        assert_eq!(two.join().unwrap().state, JobState::Succeeded);
        assert_eq!(engine.s().resources, vec![res("web", 2)]);
    }

    #[test]
    fn a_full_disk_refuses_new_jobs_and_a_job_that_fills_it_still_releases_its_locks() {
        let journal = Arc::new(MemJournal::default());
        let engine = TestEngine::with(|_| {});
        let ops = open(&engine, &journal, 2);
        journal.set_full(true);
        assert!(matches!(ops.start(run_req("k1", "web")), Err(OpError::Journal(_))));
        assert_eq!(engine.s().runs, 0);
        assert!(ops.list("chat-1").is_empty());

        journal.set_full(false);
        engine.s().fill = Some(journal.clone()); // the disk fills while the job runs
        let job = ops.start(run_req("k1", "web")).unwrap();
        assert_eq!(job.state, JobState::Succeeded);
        assert!(job.journal_error.is_some());
        assert_released(&ops);
    }

    #[test]
    fn progress_is_bounded_and_redacted() {
        let engine = TestEngine::with(|s| s.block = true);
        let ops = open(&engine, &Arc::new(MemJournal::default()), 2);
        let run = {
            let ops = ops.clone();
            std::thread::spawn(move || ops.start(run_req("k1", "web")).unwrap())
        };
        engine.wait_entered(1);
        let id = id_of(&ops, "k1");
        for i in 0..60 {
            ops.report(id, &owner(), &format!("pull {i} token=supersecretvalue {}", "é".repeat(400))).unwrap();
        }
        let p = ops.status(id, &owner()).unwrap().progress;
        assert_eq!(p.len(), MAX_PROGRESS_LINES);
        assert!(p[0].starts_with("pull 10 "));
        assert!(p.iter().all(|l| l.len() <= MAX_LINE && !l.contains("supersecretvalue")));
        engine.unblock();
        run.join().unwrap();
    }

    #[test]
    fn keeps_the_last_100_results_per_chat_under_a_byte_cap() {
        let engine = TestEngine::with(|_| {});
        let journal = Arc::new(MemJournal::default());
        let ops = open(&engine, &journal, 2);
        let first = ops.start(run_req("k0", "web")).unwrap();
        for i in 1..105 {
            ops.start(run_req(&format!("k{i}"), "web")).unwrap();
        }
        let jobs = ops.list("chat-1");
        assert_eq!(jobs.len(), KEEP_PER_CHAT);
        assert_eq!(jobs[0].key.0, "k5");
        assert_eq!(ops.status(first.id, &owner()), Err(OpError::NotFound));
        assert_eq!(journal.lines().len(), KEEP_PER_CHAT);

        let one = ops.lock().jobs.values().next().unwrap().bytes();
        ops.lock().max_bytes = one * 3;
        ops.start(run_req("last", "web")).unwrap();
        assert_eq!(ops.list("chat-1").len(), 3);
    }

    #[test]
    fn the_file_journal_round_trips_and_compacts() {
        let dir = std::env::temp_dir().join(format!("ducky-ops-{}", std::process::id()));
        let journal = Arc::new(FileJournal::new(dir.join("jobs.jsonl")).unwrap());
        assert!(journal.load().unwrap().is_empty());
        let engine = TestEngine::with(|_| {});
        let ops = Operations::open(engine.clone(), journal.clone(), 2);
        let job = ops.start(run_req("k1", "web")).unwrap();
        drop(ops);
        let ops = Operations::open(engine, journal.clone(), 2);
        assert_eq!(ops.status(job.id, &owner()).unwrap(), Job { progress: Vec::new(), journal_error: None, ..job });
        assert_eq!(journal.load().unwrap().len(), 1);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn a_jobs_action_reads_from_its_key() {
        assert_eq!(verb_of("up/t/shop/web@0"), "up");
        assert_eq!(verb_of("agent:restart:ducky-chat-web:0#2"), "restart");
        assert_eq!(verb_of("agent:0f3a9c"), "change");
    }

    #[test]
    fn a_job_puts_its_start_and_end_on_its_services_timeline() {
        use crate::sandbox::events::{store, Reader};
        let engine = TestEngine::with(|_| {});
        let ops = open(&engine, &Arc::new(MemJournal::default()), 2);
        ops.start(run_req("up/t/shop/timeline-web@0", "timeline-web")).unwrap();
        let o = owner();
        let page = store().page(Reader::Ui, &o.chat, &o.sandbox, 0, 100).unwrap();
        let said: Vec<String> = page.events.iter().filter(|e| e.draft.service == "timeline-web").filter_map(|e| e.draft.detail.as_str().map(String::from)).collect();
        assert_eq!(said, ["up started", "up done"]);
    }

    #[test]
    fn a_failed_job_tells_diagnose_its_reason_and_its_fix() {
        use crate::sandbox::events::{store, Reader};
        let o = owner();
        let cases = [
            ("why-image", "Error: sha256:f0425016: image not known\n", "image_access", "Check the image name"),
            ("why-disk", "Error: writing blob: no space left on device\n", "disk", "Free sandbox space"),
            ("why-port", "Error: rootlessport listen tcp 0.0.0.0:8080: bind: address already in use\n", "port_in_use", "Free the port"),
        ];
        for (service, said, reason, fix) in cases {
            let engine = TestEngine::with(|s| {
                s.fails_with = Some(125);
                s.says = Some(said);
            });
            let ops = open(&engine, &Arc::new(MemJournal::default()), 2);
            ops.start(run_req(&format!("up/t/shop/{service}@0"), service)).unwrap();
            let d = store().diagnose(Reader::Ui, &o.chat, &o.sandbox, service).unwrap();
            assert_eq!((d["state"].as_str(), d["reason"].as_str()), (Some("failed"), Some(reason)), "{d}");
            assert_eq!(d["exit_code"], 125);
            assert!(d["next_actions"][0].as_str().unwrap().starts_with(fix), "{d}");
            // The same service started again: no failure is left to name.
            engine.s().fails_with = None;
            ops.start(run_req(&format!("up/t/shop/{service}@1"), service)).unwrap();
            assert_eq!(store().diagnose(Reader::Ui, &o.chat, &o.sandbox, service).unwrap()["state"], "ok");
        }
    }

    #[test]
    fn a_job_someone_cancelled_is_not_called_a_failure() {
        use crate::sandbox::events::{store, Reader};
        let engine = TestEngine::with(|s| s.block = true);
        let ops = open(&engine, &Arc::new(MemJournal::default()), 2);
        // A chat of its own: the event store is the app's one, and the other tests' jobs of `owner()`
        // filled the page before this one's end came.
        let o = OwnerKey::new("chat-why-cancel", "box-why-cancel");
        let run = {
            let (ops, owner) = (ops.clone(), o.clone());
            std::thread::spawn(move || ops.start(Request { owner, ..run_req("up/t/shop/why-cancel@0", "why-cancel") }).unwrap())
        };
        engine.wait_entered(1);
        ops.cancel(id_of(&ops, "up/t/shop/why-cancel@0"), &o).unwrap();
        assert_eq!(run.join().unwrap().state, JobState::Cancelled);
        let page = store().page(Reader::Ui, &o.chat, &o.sandbox, 0, 100).unwrap();
        let rows: Vec<_> = page.events.iter().filter(|e| e.draft.service == "why-cancel").collect();
        assert_eq!(rows.len(), 2, "one start and one end");
        assert!(rows.iter().all(|e| e.draft.ok.is_none() && e.draft.reason.is_none()));
        assert_ne!(store().diagnose(Reader::Ui, &o.chat, &o.sandbox, "why-cancel").unwrap()["state"], "failed");
    }
}
