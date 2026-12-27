//! The runs of one server: start, status, cancel, and which desktop is busy.
//!
//! A run is a task. It claims its folder, opens a desktop (or uses one that is open),
//! plays the recipe with [`runner::run`], writes `result.json`, and closes the desktop if it
//! opened it, on every path. Finished runs stay readable; the oldest are forgotten after
//! [`MAX_FINISHED_RUNS`].

use std::collections::{HashMap, VecDeque};
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::exec::DesktopSteps;
use super::result::{
    self, Failure, Redactor, RepeatRecord, RunResult, RunStatus, StepError, StepRecord, ms,
};
use super::runner::{self, Observer, Outcome};
use super::schema::{Recipe, VERSION};
use super::timing::SystemClock;
use super::{MAX_FINISHED_RUNS, Problems};
use crate::capture::record::{default_dir, utc_iso, utc_timestamp};
use crate::desktop::Registry;
use crate::error::{Error, Result};

/// Step records that a run keeps in memory for `recipe_status`. The file has all of them.
const KEPT_STEPS: usize = 100;
/// Step records that a status shows.
pub const SHOWN_STEPS: usize = 30;
/// How long a cancel waits for a run to end. A step that is stuck must not block forever.
const CANCEL_WAIT: Duration = Duration::from_secs(120);

/// Everything needed to start a run.
pub struct StartRequest {
    pub recipe: Recipe,
    /// Run on this desktop. Default: open a new one, and close it at the end.
    pub desktop_id: Option<String>,
    /// Write the files here. Default: a new folder in the Videos directory.
    pub out: Option<PathBuf>,
    /// Told about the progress, besides the run itself.
    pub observer: Option<Arc<dyn Observer>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Current {
    pub step: usize,
    pub repeat: u32,
    pub action: &'static str,
}

/// What a caller can learn about a run at one moment.
#[derive(Debug, Clone, Serialize)]
pub struct Snapshot {
    pub run_id: String,
    pub name: String,
    pub status: RunStatus,
    pub output_dir: String,
    pub desktop_id: Option<String>,
    pub opened_desktop: bool,
    pub started_at: String,
    pub elapsed_ms: f64,
    pub current: Option<Current>,
    pub repeats_started: u32,
    pub steps_done: usize,
    /// The last steps. See `steps_omitted` for those before.
    pub steps: Vec<StepRecord>,
    pub steps_omitted: usize,
    pub ignored_failures: usize,
    pub failure: Option<Failure>,
    pub error: Option<StepError>,
    pub files: Vec<String>,
}

struct State {
    status: RunStatus,
    desktop_id: Option<String>,
    opened_desktop: bool,
    ended: Option<Instant>,
    current: Option<Current>,
    repeats_started: u32,
    steps_done: usize,
    steps: VecDeque<StepRecord>,
    ignored_failures: usize,
    failure: Option<Failure>,
    error: Option<StepError>,
    files: Vec<String>,
}

pub struct Run {
    pub id: String,
    pub name: String,
    pub dir: PathBuf,
    started_at: String,
    started: Instant,
    cancel: CancellationToken,
    state: Mutex<State>,
    finished: watch::Sender<bool>,
}

impl Run {
    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().expect("run state lock")
    }

    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    pub fn status(&self) -> RunStatus {
        self.state().status
    }

    pub fn desktop_id(&self) -> Option<String> {
        self.state().desktop_id.clone()
    }

    pub fn is_finished(&self) -> bool {
        self.status().is_finished()
    }

    pub fn snapshot(&self) -> Snapshot {
        let state = self.state();
        let shown = state.steps.len().min(SHOWN_STEPS);
        Snapshot {
            run_id: self.id.clone(),
            name: self.name.clone(),
            status: state.status,
            output_dir: self.dir.display().to_string(),
            desktop_id: state.desktop_id.clone(),
            opened_desktop: state.opened_desktop,
            started_at: self.started_at.clone(),
            elapsed_ms: ms(state
                .ended
                .map_or_else(|| self.started.elapsed(), |e| e - self.started)),
            current: state.current.clone(),
            repeats_started: state.repeats_started,
            steps_done: state.steps_done,
            steps: state
                .steps
                .iter()
                .skip(state.steps.len() - shown)
                .cloned()
                .collect(),
            steps_omitted: state.steps_done - shown,
            ignored_failures: state.ignored_failures,
            failure: state.failure.clone(),
            error: state.error.clone(),
            files: state.files.clone(),
        }
    }

    /// Waits until the run has ended, at most `limit`. Returns whether it has.
    pub async fn wait_finished(&self, limit: Duration) -> bool {
        let mut done = self.finished.subscribe();
        tokio::time::timeout(limit, done.wait_for(|finished| *finished))
            .await
            .is_ok_and(|r| r.is_ok())
    }

    fn base_result(&self) -> RunResult {
        let state = self.state();
        RunResult {
            result_version: result::RESULT_VERSION,
            tool_version: env!("CARGO_PKG_VERSION"),
            recipe_version: VERSION,
            run_id: self.id.clone(),
            name: self.name.clone(),
            status: state.status,
            started_at: self.started_at.clone(),
            duration_ms: 0.0,
            desktop_id: state.desktop_id.clone(),
            opened_desktop: state.opened_desktop,
            repeats: Vec::new(),
            steps: Vec::new(),
            ignored_failures: 0,
            failure: None,
            error: None,
            files: Vec::new(),
        }
    }

    fn write_result(&self, result: &RunResult) {
        if let Err(e) = result::write(&self.dir, result, false) {
            tracing::warn!(run = self.id, error = %e, "cannot write result.json");
        }
    }
}

/// Keeps the state of a run up to date while the runner plays it.
struct Progress {
    run: Arc<Run>,
    other: Option<Arc<dyn Observer>>,
}

impl Observer for Progress {
    fn repeat_started(&self, record: &RepeatRecord) {
        self.run.state().repeats_started = record.repeat;
        if let Some(other) = &self.other {
            other.repeat_started(record);
        }
    }

    fn step_started(&self, step: usize, repeat: u32, action: &'static str) {
        self.run.state().current = Some(Current {
            step,
            repeat,
            action,
        });
        if let Some(other) = &self.other {
            other.step_started(step, repeat, action);
        }
    }

    fn step_finished(&self, record: &StepRecord) {
        {
            let mut state = self.run.state();
            state.current = None;
            state.steps_done += 1;
            if record.continued {
                state.ignored_failures += 1;
            }
            state.steps.push_back(record.clone());
            while state.steps.len() > KEPT_STEPS {
                state.steps.pop_front();
            }
        }
        if let Some(other) = &self.other {
            other.step_finished(record);
        }
    }
}

#[derive(Default)]
struct Inner {
    runs: HashMap<String, Arc<Run>>,
    /// Finished runs, oldest first.
    finished: VecDeque<String>,
    /// Desktop id to the id of the run that uses it.
    busy: HashMap<String, String>,
}

/// The runs of a server.
pub struct Runs {
    registry: Arc<Registry>,
    inner: Mutex<Inner>,
}

impl Runs {
    pub fn new(registry: Arc<Registry>) -> Arc<Self> {
        Arc::new(Self {
            registry,
            inner: Mutex::default(),
        })
    }

    fn inner(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().expect("runs lock")
    }

    /// The id of the run that uses this desktop, if one does.
    pub fn busy(&self, desktop_id: &str) -> Option<String> {
        self.inner().busy.get(desktop_id).cloned()
    }

    pub fn get(&self, run_id: &str) -> Result<Arc<Run>> {
        self.inner()
            .runs
            .get(run_id)
            .cloned()
            .ok_or_else(|| Error::UnknownRun(run_id.to_owned()))
    }

    /// Starts a run and returns at once.
    pub fn start(self: &Arc<Self>, request: StartRequest) -> Result<Arc<Run>> {
        let StartRequest {
            recipe,
            desktop_id,
            out,
            observer,
        } = request;
        let id = format!("r-{}", crate::desktop::random_id()?);
        let now = SystemTime::now();
        let secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let dir = match out {
            Some(dir) => dir,
            None => default_dir()?.join(format!(
                "{}-{}-{}",
                recipe.name,
                utc_timestamp(secs),
                id.trim_start_matches("r-")
            )),
        };
        if let Some(desktop) = &desktop_id
            && !self.registry.ids().contains(desktop)
        {
            return Err(Error::UnknownDesktop(desktop.clone()));
        }
        let run = Arc::new(Run {
            id: id.clone(),
            name: recipe.name.clone(),
            dir,
            started_at: utc_iso(secs),
            started: Instant::now(),
            cancel: CancellationToken::new(),
            state: Mutex::new(State {
                status: RunStatus::Starting,
                desktop_id: desktop_id.clone(),
                opened_desktop: false,
                ended: None,
                current: None,
                repeats_started: 0,
                steps_done: 0,
                steps: VecDeque::new(),
                ignored_failures: 0,
                failure: None,
                error: None,
                files: Vec::new(),
            }),
            finished: watch::channel(false).0,
        });
        {
            // Reserve the desktop and the id before anything is written.
            let mut inner = self.inner();
            if let Some(desktop) = &desktop_id {
                if let Some(other) = inner.busy.get(desktop) {
                    return Err(Error::DesktopBusy(format!(
                        "recipe run {other} already runs on this desktop"
                    )));
                }
                inner.busy.insert(desktop.clone(), id.clone());
            }
            inner.runs.insert(id.clone(), run.clone());
        }
        if let Err(e) = claim_dir(&run) {
            self.forget(&run, desktop_id.as_deref());
            return Err(e);
        }

        let runs = self.clone();
        let task_run = run.clone();
        let task = tokio::spawn(async move {
            execute(runs, task_run, recipe, desktop_id, observer).await;
        });
        // A panic in the task must not leave the desktop busy or the run "running".
        let runs = self.clone();
        let watched = run.clone();
        tokio::spawn(async move {
            if task.await.is_err() {
                runs.abandon(&watched).await;
            }
        });
        Ok(run)
    }

    /// Takes a run that never started out of the books.
    fn forget(&self, run: &Run, desktop_id: Option<&str>) {
        let mut inner = self.inner();
        inner.runs.remove(&run.id);
        if let Some(desktop) = desktop_id {
            inner.busy.remove(desktop);
        }
    }

    /// A run whose task panicked: closes what it opened and marks it as an error.
    async fn abandon(&self, run: &Arc<Run>) {
        let (desktop, opened) = {
            let state = run.state();
            (state.desktop_id.clone(), state.opened_desktop)
        };
        if opened && let Some(desktop) = &desktop {
            let _ = self.registry.close(desktop).await;
        }
        {
            let mut state = run.state();
            state.status = RunStatus::Error;
            state.error = Some(StepError {
                code: "internal".into(),
                message: "the run stopped because of a bug in the server".into(),
            });
            state.current = None;
            state.ended = Some(Instant::now());
        }
        let mut result = run.base_result();
        result.error = run.state().error.clone();
        run.write_result(&result);
        self.mark_finished(run);
    }

    /// Records that a run has ended. Frees its desktop and forgets the oldest runs.
    fn mark_finished(&self, run: &Arc<Run>) {
        {
            let mut inner = self.inner();
            inner.busy.retain(|_, id| *id != run.id);
            inner.finished.push_back(run.id.clone());
            while inner.finished.len() > MAX_FINISHED_RUNS {
                if let Some(old) = inner.finished.pop_front() {
                    inner.runs.remove(&old);
                }
            }
        }
        run.finished.send_replace(true);
    }

    fn register_desktop(&self, run: &Run, desktop_id: &str) {
        self.inner()
            .busy
            .insert(desktop_id.to_owned(), run.id.clone());
    }

    /// Cancels a run and waits until it has ended.
    pub async fn cancel(&self, run_id: &str) -> Result<Snapshot> {
        let run = self.get(run_id)?;
        run.cancel.cancel();
        if !run.wait_finished(CANCEL_WAIT).await {
            return Err(Error::Timeout {
                what: "the recipe to stop after the cancel".into(),
                seconds: CANCEL_WAIT.as_secs_f64(),
            });
        }
        Ok(run.snapshot())
    }

    /// Cancels the run on a desktop, if there is one, and waits until it has ended.
    pub async fn cancel_on_desktop(&self, desktop_id: &str) -> Option<Snapshot> {
        let run_id = self.busy(desktop_id)?;
        self.cancel(&run_id).await.ok()
    }

    /// Cancels every run, for a server that stops.
    pub async fn cancel_all(&self) {
        let running: Vec<Arc<Run>> = self
            .inner()
            .runs
            .values()
            .filter(|r| !r.is_finished())
            .cloned()
            .collect();
        for run in &running {
            run.cancel.cancel();
        }
        for run in &running {
            if !run.wait_finished(CANCEL_WAIT).await {
                tracing::warn!(run = run.id, "a run did not stop after the cancel");
            }
        }
    }
}

/// The folder of a run: created with mode 0700, claimed by the first `result.json`. A
/// folder with a result in it is a former run, and is never touched.
fn claim_dir(run: &Run) -> Result<()> {
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&run.dir)
        .map_err(|e| {
            Error::InvalidArgument(format!(
                "cannot create the output folder {}: {e}",
                run.dir.display()
            ))
        })?;
    if !run.dir.is_dir() {
        return Err(Error::InvalidArgument(format!(
            "{} is not a folder",
            run.dir.display()
        )));
    }
    match result::write(&run.dir, &run.base_result(), true) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            Err(Error::InvalidArgument(format!(
                "{} holds a former run (it has a result.json); give another folder",
                run.dir.display()
            )))
        }
        Err(e) => Err(Error::InvalidArgument(format!(
            "cannot write into the output folder {}: {e}",
            run.dir.display()
        ))),
    }
}

async fn execute(
    runs: Arc<Runs>,
    run: Arc<Run>,
    recipe: Recipe,
    given: Option<String>,
    observer: Option<Arc<dyn Observer>>,
) {
    let redactor = Redactor::new(&recipe.secrets);
    let registry = runs.registry.clone();
    let mut result = run.base_result();

    // A desktop of its own, unless one was given.
    let desktop = match given {
        Some(id) => Ok(id),
        None => {
            tokio::select! {
                biased;
                () = run.cancel.cancelled() => Err(Error::Cancelled),
                opened = async {
                    if recipe.live {
                        registry.open_live(&run.cancel).await
                    } else {
                        registry.open(recipe.desktop.clone(), &run.cancel).await
                    }
                } => {
                    opened.map(|o| o.id)
                }
            }
        }
    };
    let opened_here = run.state().desktop_id.is_none();
    let desktop_id = match desktop {
        Ok(id) => id,
        Err(error) => {
            let cancelled = matches!(error, Error::Cancelled);
            let mut state = run.state();
            state.status = if cancelled {
                RunStatus::Cancelled
            } else {
                RunStatus::Error
            };
            if !cancelled {
                state.error = Some(redactor.step_error(&error));
            }
            state.ended = Some(Instant::now());
            result.status = state.status;
            result.error = state.error.clone();
            drop(state);
            run.write_result(&result);
            runs.mark_finished(&run);
            return;
        }
    };
    {
        let mut state = run.state();
        state.desktop_id = Some(desktop_id.clone());
        state.opened_desktop = opened_here;
        state.status = RunStatus::Running;
    }
    if opened_here {
        runs.register_desktop(&run, &desktop_id);
    }

    let mut exec = DesktopSteps::new(
        registry.clone(),
        desktop_id.clone(),
        run.dir.clone(),
        recipe.record,
        recipe.repeat.times,
        recipe.steps.len(),
    );
    let progress = Progress {
        run: run.clone(),
        other: observer,
    };
    // A live desktop that ends by itself (the user pressed stop, or locked the screen) stops
    // the run at once, also while it only waits. An isolated desktop that dies fails the
    // step that was running, which is the older and more exact report.
    let ended = Arc::new(Mutex::new(None::<Error>));
    let watch = recipe.live;
    let watcher = tokio::spawn({
        let (registry, id) = (registry.clone(), desktop_id.clone());
        let (cancel, ended) = (run.cancel.clone(), ended.clone());
        async move {
            if !watch {
                return;
            }
            let Ok(lease) = registry.lease(&id).await else {
                return;
            };
            if let Some(error) = lease.ended().await {
                drop(lease);
                *ended.lock().expect("ended lock") = Some(error);
                cancel.cancel();
            }
        }
    });
    let mut outcome = runner::run(
        &recipe,
        &SystemClock::new(),
        &mut exec,
        &run.cancel,
        &progress,
        &redactor,
    )
    .await;
    watcher.abort();
    if let Some(error) = ended.lock().expect("ended lock").take()
        && outcome.status == RunStatus::Cancelled
    {
        outcome.status = RunStatus::Error;
        outcome.error = Some(redactor.step_error(&error));
    }

    // The desktop that the run opened goes on every path. One that died is closed as well.
    if opened_here {
        let _ = registry.close(&desktop_id).await;
    }

    let result = finish_result(result, &desktop_id, opened_here, outcome);
    {
        let mut state = run.state();
        state.status = result.status;
        state.failure = result.failure.clone();
        state.error = result.error.clone();
        state.files = result.files.clone();
        state.current = None;
        state.ended = Some(Instant::now());
    }
    run.write_result(&result);
    runs.mark_finished(&run);
}

fn finish_result(
    mut result: RunResult,
    desktop_id: &str,
    opened: bool,
    outcome: Outcome,
) -> RunResult {
    let mut files: Vec<String> = outcome.files;
    for step in &outcome.steps {
        files.extend(step.files.iter().cloned());
    }
    if let Some(shot) = outcome.failure.as_ref().and_then(|f| f.screenshot.clone()) {
        files.push(shot);
    }
    files.push("result.json".to_owned());
    files.sort();
    files.dedup();
    result.status = outcome.status;
    result.duration_ms = ms(outcome.duration);
    result.desktop_id = Some(desktop_id.to_owned());
    result.opened_desktop = opened;
    result.repeats = outcome.repeats;
    result.steps = outcome.steps;
    result.ignored_failures = outcome.ignored_failures;
    result.failure = outcome.failure;
    result.error = outcome.error;
    result.files = files;
    result
}

/// Makes problems of a recipe into one error for a tool call.
pub fn invalid(problems: &Problems) -> Error {
    Error::InvalidRecipe(problems.to_string())
}
