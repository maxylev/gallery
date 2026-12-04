//! The background job runner: a persistent queue on the `jobs` table executed by
//! `collect.workers` blocking threads.
//!
//! Kinds: `search` (a query or Yandex URL into a gallery), `similar` (images like one
//! of the gallery's), `upload` (search by a stored picture) and `enrich` (AI text).
//! Progress is written to the row at most about once a second (immediately when a
//! CAPTCHA appears or goes away), so pages can poll it.
//!
//! * **Stop** triggers the job's [`Interrupt`]: the run ends at the next safe point,
//!   keeps what it saved, and the job becomes `cancelled`. A queued job is cancelled
//!   without running.
//! * **Retry** puts a failed or cancelled job back in the queue with the same parameters.
//! * **CAPTCHA**: the pipeline first rotates to another proxy (`proxy.rotate_on_challenge`).
//!   If the challenge reaches the job, it pauses in state `verifying` with the challenge
//!   URL in its progress, until staff **Continue** (the blocked request is repeated in the
//!   same HTTP session), **Stop**, import a saved results page, or `collect.verify_timeout_secs`
//!   pass (the job then fails with that reason).
//! * **Restart**: jobs that were `running` or `verifying` when the process ended are put
//!   back in the queue (progress reset, `note: restarted`). Items already saved are
//!   remembered by the pipeline, so the repeated run only continues the work. A
//!   graceful shutdown does the same to jobs it interrupts.
//!
//! Uploaded pictures of `upload` jobs live in `<data_dir>/uploads/` (never in memory) and
//! are deleted when the job is done or cancelled; those of failed jobs stay for a retry
//! and are swept after a week.

use std::{
    collections::HashMap,
    fs,
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::{Map, Value, json};

use super::AppState;
use crate::{
    Challenge, Interrupt, Outcome as PipelineOutcome, Progress, Sink, SiteSink,
    db::{
        galleries,
        jobs::{self, Job, JobKind, JobState},
    },
    enrich::{self, SiteScope},
    media::MediaStore,
};

/// How often progress is written to the database at most.
const PROGRESS_EVERY: Duration = Duration::from_secs(1);
/// How long a worker sleeps before it looks for jobs again.
const IDLE_WAIT: Duration = Duration::from_secs(2);
/// Stored pictures of failed jobs are kept this long.
const UPLOAD_KEEP: Duration = Duration::from_secs(7 * 24 * 3600);

/// The directory of stored upload pictures and saved results pages.
pub fn upload_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("uploads")
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// What staff answered at a CAPTCHA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Waiting,
    /// Repeat the blocked request.
    Continue,
    Stop,
    /// Continue with a results page saved in a browser: its URL and the stored file.
    Import {
        url: String,
        file: PathBuf,
    },
}

struct Gate {
    answer: Mutex<Answer>,
    changed: Condvar,
}

struct Active {
    interrupt: Interrupt,
    gate: Arc<Gate>,
}

struct Shared {
    active: Mutex<HashMap<i64, Active>>,
    wake: Mutex<u64>,
    woken: Condvar,
    stopping: AtomicBool,
    threads: Mutex<Vec<JoinHandle<()>>>,
}

/// The job runner of an application. Cheap to clone.
#[derive(Clone)]
pub struct Jobs(Arc<Shared>);

impl Default for Jobs {
    fn default() -> Self {
        Self::new()
    }
}

impl Jobs {
    pub fn new() -> Self {
        Self(Arc::new(Shared {
            active: Mutex::new(HashMap::new()),
            wake: Mutex::new(0),
            woken: Condvar::new(),
            stopping: AtomicBool::new(false),
            threads: Mutex::new(Vec::new()),
        }))
    }

    /// Tell idle workers there may be a new job.
    pub fn kick(&self) {
        *lock(&self.0.wake) += 1;
        self.0.woken.notify_all();
    }

    /// Whether the job runs in this process right now.
    pub fn is_active(&self, id: i64) -> bool {
        lock(&self.0.active).contains_key(&id)
    }

    /// Ask a running job to stop. Returns whether it was running here.
    pub fn stop(&self, id: i64) -> bool {
        let active = lock(&self.0.active);
        let Some(job) = active.get(&id) else {
            return false;
        };
        job.interrupt.trigger();
        Self::answer_gate(&job.gate, Answer::Stop);
        true
    }

    /// Answer a job waiting at a CAPTCHA. Returns whether it was waiting.
    pub fn answer(&self, id: i64, answer: Answer) -> bool {
        let active = lock(&self.0.active);
        let Some(job) = active.get(&id) else {
            return false;
        };
        let mut slot = lock(&job.gate.answer);
        if *slot != Answer::Waiting {
            return false;
        }
        *slot = answer;
        job.gate.changed.notify_all();
        true
    }

    fn answer_gate(gate: &Gate, answer: Answer) {
        let mut slot = lock(&gate.answer);
        if *slot == Answer::Waiting {
            *slot = answer;
        }
        gate.changed.notify_all();
    }

    /// Requeue what a previous process left running, sweep old uploads and start
    /// `collect.workers` workers running `executor`.
    pub fn start(&self, state: &AppState, executor: Arc<dyn Executor>) -> Result<()> {
        state.db.write_quiet(|tx| {
            let requeued = jobs::recover_interrupted(tx)?;
            if requeued > 0 {
                tracing::info!("{requeued} interrupted job(s) were put back in the queue");
            }
            Ok(())
        })?;
        sweep_uploads(&upload_dir(state.db.dir()));
        self.0.stopping.store(false, Ordering::SeqCst);
        let mut threads = lock(&self.0.threads);
        for n in 0..state.config.collect.workers {
            let (jobs, state, executor) = (self.clone(), state.clone(), executor.clone());
            let handle = thread::Builder::new()
                .name(format!("job-worker-{n}"))
                .spawn(move || jobs.work(&state, executor.as_ref()))
                .context("start a job worker")?;
            threads.push(handle);
        }
        Ok(())
    }

    /// Interrupt every running job (they are requeued), stop the workers and wait for them.
    pub fn shutdown(&self) {
        self.0.stopping.store(true, Ordering::SeqCst);
        for job in lock(&self.0.active).values() {
            job.interrupt.trigger();
            Self::answer_gate(&job.gate, Answer::Stop);
        }
        self.kick();
        let handles: Vec<_> = lock(&self.0.threads).drain(..).collect();
        for handle in handles {
            let _ = handle.join();
        }
    }

    fn work(&self, state: &AppState, executor: &dyn Executor) {
        while !self.0.stopping.load(Ordering::SeqCst) {
            let seen = *lock(&self.0.wake);
            let claimed = state.db.write_quiet(|tx| jobs::claim_next(tx));
            match claimed {
                Ok(Some(job)) => self.run(state, executor, job),
                Ok(None) => {
                    let guard = lock(&self.0.wake);
                    if *guard == seen && !self.0.stopping.load(Ordering::SeqCst) {
                        let _ = self.0.woken.wait_timeout(guard, IDLE_WAIT);
                    }
                }
                Err(error) => {
                    tracing::error!("claiming a job failed: {error:#}");
                    thread::sleep(IDLE_WAIT);
                }
            }
        }
    }

    fn run(&self, state: &AppState, executor: &dyn Executor, job: Job) {
        let id = job.id;
        let interrupt = Interrupt::new();
        let gate = Arc::new(Gate {
            answer: Mutex::new(Answer::Waiting),
            changed: Condvar::new(),
        });
        lock(&self.0.active).insert(
            id,
            Active {
                interrupt: interrupt.clone(),
                gate: gate.clone(),
            },
        );
        let ctx = JobCtx {
            state: state.clone(),
            kind: job.kind,
            job,
            interrupt: interrupt.clone(),
            gate,
            shared: self.0.clone(),
            tracker: Mutex::new(Tracker::new()),
            timed_out: AtomicBool::new(false),
            picture: Mutex::new(None),
        };
        let result = panic::catch_unwind(AssertUnwindSafe(|| executor.run(&ctx)));
        lock(&self.0.active).remove(&id);
        let shutting_down = self.0.stopping.load(Ordering::SeqCst);
        let (next, error): (JobState, Option<String>) = match result {
            Ok(Ok(_)) if shutting_down => (JobState::Queued, None),
            Ok(Ok(_)) if interrupt.is_triggered() => (JobState::Cancelled, None),
            Ok(Ok(_)) => (JobState::Done, None),
            Ok(Err(_)) if shutting_down => (JobState::Queued, None),
            Ok(Err(_)) if interrupt.is_triggered() => (JobState::Cancelled, None),
            Ok(Err(error)) => (JobState::Failed, Some(format!("{error:#}"))),
            Err(_) => (JobState::Failed, Some("the job crashed".to_owned())),
        };
        ctx.flush(next == JobState::Queued);
        let finish = state.db.write_quiet(|tx| {
            if next == JobState::Queued {
                // Interrupted by shutdown: run again after the restart.
                tx.execute(
                    "UPDATE jobs SET state = 'queued', progress = ?2 WHERE id = ?1",
                    rusqlite::params![id, json!({"note": "restarted"}).to_string()],
                )?;
                return Ok(());
            }
            jobs::set_state(tx, id, next, error.as_deref())
        });
        if let Err(error) = finish {
            tracing::error!("finishing job {id} failed: {error:#}");
        }
        if matches!(next, JobState::Done | JobState::Cancelled)
            && let Some(file) = ctx.job.params.get("file").and_then(Value::as_str)
        {
            remove_upload(state.db.dir(), file);
        }
        // Collected pictures change the public pages.
        state.cache.bump();
    }
}

/// Delete a stored upload by the name saved in the job's parameters.
pub fn remove_upload(data_dir: &Path, file: &str) {
    if file.contains(['/', '\\']) || file.starts_with('.') {
        return;
    }
    let _ = fs::remove_file(upload_dir(data_dir).join(file));
}

fn sweep_uploads(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| SystemTime::now().duration_since(modified).ok())
            .is_some_and(|age| age > UPLOAD_KEEP);
        if old {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Throttled progress persistence.
struct Tracker {
    progress: Map<String, Value>,
    written: Option<Instant>,
    dirty: bool,
}

impl Tracker {
    fn new() -> Self {
        Self {
            progress: Map::new(),
            written: None,
            dirty: false,
        }
    }
}

/// What a job run needs and reports through: the job, its stop flag, progress and
/// the CAPTCHA pause.
pub struct JobCtx {
    pub state: AppState,
    pub kind: JobKind,
    pub job: Job,
    pub interrupt: Interrupt,
    gate: Arc<Gate>,
    shared: Arc<Shared>,
    tracker: Mutex<Tracker>,
    timed_out: AtomicBool,
    /// The key of the uploaded picture of an upload job, once stored.
    picture: Mutex<Option<String>>,
}

impl JobCtx {
    /// Change the progress report; it is written to the database about once a second.
    pub fn update(&self, change: impl FnOnce(&mut Map<String, Value>)) {
        self.change(change, false);
    }

    fn change(&self, change: impl FnOnce(&mut Map<String, Value>), force: bool) {
        let snapshot = {
            let mut tracker = lock(&self.tracker);
            change(&mut tracker.progress);
            tracker.dirty = true;
            let due = tracker
                .written
                .is_none_or(|at| at.elapsed() >= PROGRESS_EVERY);
            (force || due).then(|| {
                tracker.written = Some(Instant::now());
                tracker.dirty = false;
                Value::Object(tracker.progress.clone())
            })
        };
        if let Some(progress) = snapshot {
            self.persist(&progress);
        }
    }

    fn persist(&self, progress: &Value) {
        let id = self.job.id;
        let result = self
            .state
            .db
            .write_quiet(|tx| jobs::set_progress(tx, id, progress));
        if let Err(error) = result {
            tracing::warn!("saving the progress of job {id} failed: {error:#}");
        }
    }

    /// Write pending progress now (a requeued job gets a clean slate instead).
    fn flush(&self, requeued: bool) {
        if requeued {
            return;
        }
        let snapshot = {
            let mut tracker = lock(&self.tracker);
            let dirty = tracker.dirty;
            tracker.dirty = false;
            dirty.then(|| Value::Object(tracker.progress.clone()))
        };
        if let Some(progress) = snapshot {
            self.persist(&progress);
        }
    }

    /// A pipeline event.
    pub fn progress(&self, event: Progress) {
        let similar = matches!(self.kind, JobKind::Similar | JobKind::Upload);
        self.update(|p| {
            let add = |p: &mut Map<String, Value>, key: &str, n: u64| {
                let now = p.get(key).and_then(Value::as_u64).unwrap_or(0);
                p.insert(key.to_owned(), json!(now + n));
            };
            match event {
                Progress::FetchingPage { page, max_pages } => {
                    p.insert("page".into(), json!(page));
                    p.insert("max_pages".into(), json!(max_pages));
                }
                Progress::FetchingOriginal { attempt, limit, .. } => {
                    p.insert("attempt".into(), json!(attempt));
                    p.insert("limit".into(), json!(limit));
                }
                Progress::PageProcessed {
                    already_archived, ..
                } if similar => add(p, "linked", already_archived as u64),
                Progress::UsingReverseSearch => {
                    p.insert("note".into(), json!("reverse_search"));
                }
                Progress::OriginalDone { outcome, .. } => match outcome {
                    PipelineOutcome::Saved => add(p, "saved", 1),
                    PipelineOutcome::Review => add(p, "review", 1),
                    PipelineOutcome::Duplicate => add(p, "duplicates", 1),
                    PipelineOutcome::Unavailable => add(p, "unavailable", 1),
                    _ => {}
                },
                _ => {}
            }
        });
    }

    /// Handle a CAPTCHA that reached the job: pause in `verifying` and wait for
    /// staff. Returns `true` to repeat the blocked request.
    pub fn challenge(&self, challenge: &Challenge) -> bool {
        if self.interrupt.is_triggered() || self.shared.stopping.load(Ordering::SeqCst) {
            return false;
        }
        *lock(&self.gate.answer) = Answer::Waiting;
        let url = challenge.url.to_string();
        let can_import = challenge.can_import_results;
        self.change(
            |p| {
                p.insert("challenge".into(), json!(url));
                p.insert("can_import".into(), json!(can_import));
                let n = p.get("verifications").and_then(Value::as_u64).unwrap_or(0);
                p.insert("verifications".into(), json!(n + 1));
            },
            true,
        );
        let id = self.job.id;
        let _ = self
            .state
            .db
            .write_quiet(|tx| jobs::set_state(tx, id, JobState::Verifying, None));
        let timeout = Duration::from_secs(self.state.config.collect.verify_timeout_secs);
        let deadline = Instant::now() + timeout;
        let answer = {
            let mut slot = lock(&self.gate.answer);
            loop {
                if *slot != Answer::Waiting {
                    break slot.clone();
                }
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    self.timed_out.store(true, Ordering::SeqCst);
                    break Answer::Stop;
                }
                slot = self
                    .gate
                    .changed
                    .wait_timeout(slot, left)
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
            }
        };
        let _ = self
            .state
            .db
            .write_quiet(|tx| jobs::set_state(tx, id, JobState::Running, None));
        self.change(
            |p| {
                p.remove("challenge");
                p.remove("can_import");
            },
            true,
        );
        match answer {
            Answer::Continue => true,
            Answer::Import { .. } => {
                // The pipeline gives up on the blocked listing; the executor then reads
                // the saved page (`take_import`).
                *lock(&self.gate.answer) = answer;
                false
            }
            Answer::Stop | Answer::Waiting => false,
        }
    }

    /// The saved results page staff provided at a CAPTCHA, if any.
    pub fn take_import(&self) -> Option<(String, PathBuf)> {
        let mut slot = lock(&self.gate.answer);
        match std::mem::replace(&mut *slot, Answer::Waiting) {
            Answer::Import { url, file } => Some((url, file)),
            other => {
                *slot = other;
                None
            }
        }
    }

    /// Whether the last CAPTCHA wait ended because nobody answered in time.
    pub fn verify_timed_out(&self) -> bool {
        self.timed_out.load(Ordering::SeqCst)
    }
}

/// What a finished run reports.
#[derive(Debug, Default)]
pub struct RunOutcome {
    /// Extra fields for the final progress report.
    pub extra: Map<String, Value>,
}

/// Runs the work of one job. The default is [`PipelineExecutor`]; tests plug in fakes.
pub trait Executor: Send + Sync + 'static {
    fn run(&self, ctx: &JobCtx) -> Result<RunOutcome>;
}

fn text_param<'a>(job: &'a Job, key: &str) -> Option<&'a str> {
    job.params.get(key).and_then(Value::as_str)
}

fn number_param(job: &Job, key: &str) -> Option<usize> {
    job.params
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|n| usize::try_from(n).ok())
}

/// The real thing: the collection pipeline and the enrichment worker.
pub struct PipelineExecutor;

impl Executor for PipelineExecutor {
    fn run(&self, ctx: &JobCtx) -> Result<RunOutcome> {
        let state = &ctx.state;
        let job = &ctx.job;
        let mut config = state.config.clone();
        if let Some(limit) = number_param(job, "limit") {
            config.archive.limit = limit;
        }
        if let Some(pages) = number_param(job, "max_pages") {
            config.archive.max_pages = pages;
        }
        config.validate()?;
        if job.kind == JobKind::Enrich {
            return run_enrich(ctx, &config);
        }
        let gallery_id = job.gallery_id.context("the job has no gallery")?;
        let gallery = state
            .db
            .read(|conn| galleries::get(conn, gallery_id))?
            .context("the gallery was deleted")?;
        let mut sink = SiteSink::new(&state.db, &config, &gallery)
            .with_interrupt(ctx.interrupt.clone())
            .added_by(job.user_id);
        let progress = |event: Progress| ctx.progress(event);
        let retry = |challenge: &Challenge| ctx.challenge(challenge);
        let online = match job.kind {
            JobKind::Search => {
                let input = text_param(job, "input").context("the job has no query")?;
                crate::collect_with_challenge_retry(input, &mut sink, progress, retry)
            }
            JobKind::Similar => {
                let key = text_param(job, "key").context("the job has no image")?;
                crate::collect_similar(
                    key,
                    text_param(job, "results_url"),
                    &mut sink,
                    progress,
                    retry,
                )
            }
            JobKind::Upload => {
                let name = text_param(job, "file").context("the job has no picture")?;
                let path = stored_file(state.db.dir(), name)?;
                let picture = crate::collect_picture(&path, &mut sink)?;
                *lock(&ctx.picture) = Some(picture.key.clone());
                crate::collect_similar(
                    &picture.key,
                    text_param(job, "results_url"),
                    &mut sink,
                    progress,
                    retry,
                )
            }
            JobKind::Enrich => unreachable!("handled above"),
        };
        let report = match online {
            Err(error) if error.downcast_ref::<Challenge>().is_some() => match ctx.take_import() {
                Some((url, file)) => {
                    let progress = |event: Progress| ctx.progress(event);
                    let key = match job.kind {
                        JobKind::Similar => text_param(job, "key").map(str::to_owned),
                        JobKind::Upload => lock(&ctx.picture).clone(),
                        _ => None,
                    };
                    let result = match key {
                        Some(key) => crate::collect_saved_similar_page(
                            &key, &url, &file, &mut sink, progress,
                        ),
                        None => crate::collect_saved_page(&url, &file, &mut sink, progress),
                    };
                    let _ = fs::remove_file(&file);
                    result?
                }
                None if ctx.verify_timed_out() => {
                    bail!("Yandex asked for verification and nobody answered in time")
                }
                None => return Err(error),
            },
            other => other?,
        };
        let mut extra = Map::new();
        extra.insert("stop".into(), serde_json::to_value(report.stop)?);
        extra.insert("pages".into(), json!(report.pages));
        if let Some(next) = &report.next_page {
            extra.insert("next_page".into(), json!(next.to_string()));
        }
        ctx.update(|p| {
            for (key, value) in &extra {
                p.insert(key.clone(), value.clone());
            }
            p.insert("saved".into(), json!(report.saved));
            p.insert("review".into(), json!(report.review));
            p.insert("duplicates".into(), json!(report.duplicates));
            p.insert("unavailable".into(), json!(report.unavailable));
        });
        let _ = Sink::finish(&mut sink);
        Ok(RunOutcome { extra })
    }
}

/// The stored file of an upload job, checked to be a plain file name in the uploads directory.
fn stored_file(data_dir: &Path, name: &str) -> Result<PathBuf> {
    if name.contains(['/', '\\']) || name.starts_with('.') {
        bail!("invalid stored file name");
    }
    let path = upload_dir(data_dir).join(name);
    if !path.is_file() {
        return Err(anyhow!(
            "the uploaded picture is no longer stored; upload it again"
        ));
    }
    Ok(path)
}

fn run_enrich(ctx: &JobCtx, config: &crate::Config) -> Result<RunOutcome> {
    let state = &ctx.state;
    let scope = SiteScope {
        gallery_id: ctx.job.gallery_id,
        retry_failed: ctx
            .job
            .params
            .get("retry_failed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
    };
    let media = MediaStore::new(state.db.dir());
    let mut report = |progress: enrich::SiteProgress| {
        ctx.update(|p| {
            p.insert("handled".into(), json!(progress.handled));
            p.insert("total".into(), json!(progress.total));
            if progress.error.is_some() {
                let n = p.get("failed").and_then(Value::as_u64).unwrap_or(0);
                p.insert("failed".into(), json!(n + 1));
            }
        });
    };
    let report = enrich::run_site(
        &state.db,
        &media,
        config,
        &scope,
        number_param(&ctx.job, "limit"),
        &ctx.interrupt,
        &mut report,
    )?;
    let mut extra = Map::new();
    extra.insert("done".into(), json!(report.done));
    extra.insert("failed".into(), json!(report.failed));
    ctx.update(|p| {
        for (key, value) in &extra {
            p.insert(key.clone(), value.clone());
        }
    });
    Ok(RunOutcome { extra })
}
