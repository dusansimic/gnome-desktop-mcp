//! Plays the steps of a recipe on a clock.
//!
//! The loop is generic over a [`Clock`] and an [`Executor`], so the order of steps, the
//! timing rules, failures and cancel are tested with a fake clock and a fake executor. The
//! real executor is in [`super::exec`].
//!
//! A cancel stops the run at once, also in the middle of a step: the step's future is
//! dropped, which stops input operations through their own guards. Then held input is
//! released, recordings are finished and the run ends.

use std::future::Future;
use std::time::Duration;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::result::{
    Failure, Redactor, RepeatRecord, RunStatus, StepError, StepRecord, StepStatus, ms,
};
use super::schema::{Action, Recipe, Step};
use super::timing::{Clock, Timeline, Verdict, follow, late_by, repeat_due, repeat_start, verdict};
use crate::error::{Error, Result};

/// Where a step is in the run.
#[derive(Debug, Clone, Copy)]
pub struct StepContext {
    /// Counted from 1.
    pub repeat: u32,
    pub repeats: u32,
    /// Steps in the file.
    pub steps: usize,
}

/// What a step reports when it worked.
#[derive(Debug, Default)]
pub struct StepOutput {
    /// Files the step wrote, relative to the folder of the run.
    pub files: Vec<String>,
    pub detail: Option<Value>,
}

/// What the steps act on.
pub trait Executor: Send {
    /// Before the clock starts, for example to start the recording of the whole run.
    /// Returns the files it made.
    fn begin(&mut self) -> impl Future<Output = Result<Vec<String>>> + Send;

    /// Runs one step. Dropping the future must stop it.
    fn run_step(
        &mut self,
        context: StepContext,
        step: &Step,
    ) -> impl Future<Output = Result<StepOutput>> + Send;

    /// Lets go of every key and button, and returns when none is held.
    fn release_input(&mut self) -> impl Future<Output = ()> + Send;

    /// A picture of the screen after a failure: its file, if one could be taken.
    fn failure_screenshot(&mut self) -> impl Future<Output = Option<String>> + Send;

    /// After the last step on every path: stops recordings. Returns their files.
    fn finish(&mut self) -> impl Future<Output = Vec<String>> + Send;
}

/// Told about the progress, as it happens.
pub trait Observer: Send + Sync {
    fn repeat_started(&self, _record: &RepeatRecord) {}
    fn step_started(&self, _step: usize, _repeat: u32, _action: &'static str) {}
    fn step_finished(&self, _record: &StepRecord) {}
}

impl Observer for () {}

/// How a run ended, with everything it recorded.
#[derive(Debug)]
pub struct Outcome {
    pub status: RunStatus,
    pub failure: Option<Failure>,
    /// A failure of the run itself, before the first step.
    pub error: Option<StepError>,
    pub repeats: Vec<RepeatRecord>,
    pub steps: Vec<StepRecord>,
    pub ignored_failures: usize,
    /// From the start of the clock to the end of the last step.
    pub duration: Duration,
    /// Files of the run-wide recording and of recordings that steps left running.
    pub files: Vec<String>,
}

/// Waits for `future`, or returns `None` as soon as the run is cancelled.
async fn unless_cancelled<T>(
    cancel: &CancellationToken,
    future: impl Future<Output = T>,
) -> Option<T> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => None,
        value = future => Some(value),
    }
}

struct Run<'a, C, E> {
    recipe: &'a Recipe,
    clock: &'a C,
    exec: &'a mut E,
    cancel: &'a CancellationToken,
    observer: &'a dyn Observer,
    redactor: &'a Redactor,
    outcome: Outcome,
}

/// Plays `recipe`. Returns when it has passed, failed, or was cancelled; never early.
pub async fn run<C: Clock, E: Executor>(
    recipe: &Recipe,
    clock: &C,
    exec: &mut E,
    cancel: &CancellationToken,
    observer: &dyn Observer,
    redactor: &Redactor,
) -> Outcome {
    let mut run = Run {
        recipe,
        clock,
        exec,
        cancel,
        observer,
        redactor,
        outcome: Outcome {
            status: RunStatus::Passed,
            failure: None,
            error: None,
            repeats: Vec::new(),
            steps: Vec::new(),
            ignored_failures: 0,
            duration: Duration::ZERO,
            files: Vec::new(),
        },
    };
    run.play().await;
    run.outcome.files.extend(run.exec.finish().await);
    run.outcome
}

impl<C: Clock, E: Executor> Run<'_, C, E> {
    async fn play(&mut self) {
        match self.exec.begin().await {
            Ok(files) => self.outcome.files.extend(files),
            Err(e) => {
                self.outcome.status = RunStatus::Error;
                self.outcome.error = Some(self.redactor.step_error(&e));
                return;
            }
        }
        if self.cancel.is_cancelled() {
            self.outcome.status = RunStatus::Cancelled;
            return;
        }
        self.clock.start();
        let every = self.recipe.repeat.every;
        let mut previous_end = None;
        for repeat in 1..=self.recipe.repeat.times {
            let due = repeat_due(repeat - 1, every);
            let start = repeat_start(due, previous_end);
            if unless_cancelled(self.cancel, self.clock.sleep_until(start))
                .await
                .is_none()
            {
                self.outcome.status = RunStatus::Cancelled;
                return;
            }
            let began = self.clock.now();
            let record = RepeatRecord {
                repeat,
                planned_ms: ms(due),
                started_ms: ms(began),
                late_ms: ms(late_by(due, began)),
            };
            self.observer.repeat_started(&record);
            self.outcome.repeats.push(record);

            if !self.play_repeat(repeat, start).await {
                self.outcome.duration = self.clock.now();
                return;
            }
            previous_end = Some(self.clock.now());
        }
        self.outcome.duration = self.clock.now();
    }

    /// Plays the steps of one repeat. `false` ends the run.
    async fn play_repeat(&mut self, repeat: u32, start: Duration) -> bool {
        let context = StepContext {
            repeat,
            repeats: self.recipe.repeat.times,
            steps: self.recipe.steps.len(),
        };
        let mut timeline = Timeline::new(start, self.recipe.every);
        for step in &self.recipe.steps {
            let planned = timeline.plan(step.timing);
            if unless_cancelled(self.cancel, self.clock.sleep_until(planned))
                .await
                .is_none()
            {
                self.outcome.status = RunStatus::Cancelled;
                return false;
            }
            let now = self.clock.now();
            let late = late_by(planned, now);
            let kind_follow = follow(step.action.kind(), step.action.planned_length());
            let mut record = StepRecord {
                step: step.number,
                repeat,
                action: step.action.name(),
                name: step.name.as_deref().map(|n| self.redactor.clean(n)),
                planned_ms: ms(planned),
                started_ms: None,
                ended_ms: None,
                late_ms: ms(late),
                status: StepStatus::Passed,
                error: None,
                continued: false,
                files: Vec::new(),
                detail: None,
            };
            let error = match verdict(late, step.on_late) {
                Verdict::Skip => {
                    record.status = StepStatus::Skipped;
                    self.finish_record(record);
                    timeline.done(planned, kind_follow, now);
                    continue;
                }
                Verdict::Fail => {
                    record.started_ms = Some(ms(now));
                    Error::StepLate {
                        late_ms: u64::try_from(late.as_millis()).unwrap_or(u64::MAX),
                    }
                }
                Verdict::Run => {
                    record.started_ms = Some(ms(now));
                    self.observer
                        .step_started(step.number, repeat, step.action.name());
                    match self.execute(context, step, now).await {
                        None => {
                            record.status = StepStatus::Cancelled;
                            record.ended_ms = Some(ms(self.clock.now()));
                            self.finish_record(record);
                            self.outcome.status = RunStatus::Cancelled;
                            return false;
                        }
                        Some(Ok(output)) => {
                            let ended = self.clock.now();
                            record.ended_ms = Some(ms(ended));
                            record.files = output.files;
                            record.detail = output.detail;
                            self.finish_record(record);
                            timeline.done(planned, kind_follow, ended);
                            continue;
                        }
                        Some(Err(e)) => e,
                    }
                }
            };

            // The step failed, or was too late and said so.
            let ended = self.clock.now();
            record.status = StepStatus::Failed;
            record.ended_ms = Some(ms(ended));
            let step_error = self.redactor.step_error(&error);
            record.error = Some(step_error.clone());
            if step.continue_on_error {
                record.continued = true;
                self.outcome.ignored_failures += 1;
                self.finish_record(record);
                timeline.done(planned, kind_follow, ended);
                continue;
            }
            self.finish_record(record);
            self.exec.release_input().await;
            let screenshot = self.exec.failure_screenshot().await;
            self.outcome.status = RunStatus::Failed;
            self.outcome.failure = Some(Failure {
                step: step.number,
                repeat,
                action: step.action.name(),
                code: step_error.code,
                message: step_error.message,
                screenshot,
            });
            return false;
        }
        true
    }

    fn finish_record(&mut self, record: StepRecord) {
        self.observer.step_finished(&record);
        self.outcome.steps.push(record);
    }

    /// Runs the action. `None` if the run was cancelled meanwhile, after letting go of input.
    async fn execute(
        &mut self,
        context: StepContext,
        step: &Step,
        started: Duration,
    ) -> Option<Result<StepOutput>> {
        let result = match &step.action {
            Action::Sleep(length) => {
                unless_cancelled(self.cancel, self.clock.sleep_until(started + *length))
                    .await
                    .map(|()| Ok(StepOutput::default()))
            }
            _ => unless_cancelled(self.cancel, self.exec.run_step(context, step)).await,
        };
        if result.is_none() {
            // The future of the step is dropped. Input operations clean up on their own;
            // this returns when nothing is held any more.
            self.exec.release_input().await;
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::desktop::{AppTarget, DesktopOptions};
    use crate::recipe::schema::{OnLate, Repeat, Timing};
    use crate::recipe::timing::fake::FakeClock;

    const fn ms_(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn step(number: usize, action: Action) -> Step {
        Step {
            number,
            name: None,
            action,
            timing: Timing::default(),
            on_late: OnLate::Run,
            continue_on_error: false,
            loc: Default::default(),
        }
    }

    fn press(number: usize) -> Step {
        step(number, Action::Press("a".into()))
    }

    fn launch(number: usize) -> Step {
        step(
            number,
            Action::Launch {
                target: AppTarget::Id("x".into()),
                cwd: None,
                env: vec![],
            },
        )
    }

    fn recipe(steps: Vec<Step>) -> Recipe {
        Recipe {
            name: "t".into(),
            desktop: DesktopOptions::default(),
            live: false,
            every: ms_(100),
            repeat: Repeat::default(),
            record: false,
            steps,
            secrets: vec!["hunter2-secret".into()],
        }
    }

    /// Takes the time that the test gives each step, and fails the steps it is told to.
    #[derive(Default)]
    struct Fake<'a> {
        clock: Option<&'a FakeClock>,
        /// How long each step takes, by step number. Default: nothing.
        takes: Vec<(usize, Duration)>,
        fails: Vec<(usize, Error)>,
        /// Only in this repeat, if set.
        takes_repeat: Option<u32>,
        /// Steps whose future never ends. The run is cancelled when one starts.
        hangs: Vec<usize>,
        cancel_on_hang: Option<CancellationToken>,
        ran: Vec<(usize, u32, Duration)>,
        released: AtomicUsize,
        screenshots: AtomicUsize,
        finished: AtomicUsize,
        begun: AtomicUsize,
        begin_fails: bool,
    }

    impl Executor for Fake<'_> {
        async fn begin(&mut self) -> Result<Vec<String>> {
            self.begun.fetch_add(1, Ordering::SeqCst);
            if self.begin_fails {
                return Err(Error::Capture("no recording".into()));
            }
            Ok(vec!["recording.webm".into()])
        }

        async fn run_step(&mut self, context: StepContext, step: &Step) -> Result<StepOutput> {
            let clock = self.clock.expect("a clock");
            self.ran.push((step.number, context.repeat, clock.now()));
            if self.hangs.contains(&step.number) {
                if let Some(token) = &self.cancel_on_hang {
                    token.cancel();
                }
                std::future::pending::<()>().await;
            }
            let applies = self.takes_repeat.is_none_or(|r| r == context.repeat);
            if let Some((_, d)) = self.takes.iter().find(|(n, _)| *n == step.number)
                && applies
            {
                clock.advance(*d);
            }
            if let Some(at) = self.fails.iter().position(|(n, _)| *n == step.number) {
                return Err(self.fails.remove(at).1);
            }
            Ok(StepOutput::default())
        }

        async fn release_input(&mut self) {
            self.released.fetch_add(1, Ordering::SeqCst);
        }

        async fn failure_screenshot(&mut self) -> Option<String> {
            self.screenshots.fetch_add(1, Ordering::SeqCst);
            Some("failure.png".into())
        }

        async fn finish(&mut self) -> Vec<String> {
            self.finished.fetch_add(1, Ordering::SeqCst);
            Vec::new()
        }
    }

    #[derive(Default)]
    struct Seen(Mutex<Vec<String>>);

    impl Observer for Seen {
        fn repeat_started(&self, r: &RepeatRecord) {
            self.0.lock().unwrap().push(format!("repeat {}", r.repeat));
        }
        fn step_started(&self, step: usize, repeat: u32, _: &'static str) {
            self.0
                .lock()
                .unwrap()
                .push(format!("start {repeat}.{step}"));
        }
        fn step_finished(&self, r: &StepRecord) {
            self.0
                .lock()
                .unwrap()
                .push(format!("end {}.{} {:?}", r.repeat, r.step, r.status));
        }
    }

    async fn play(recipe: &Recipe, exec: &mut Fake<'_>, clock: &FakeClock) -> Outcome {
        run(
            recipe,
            clock,
            exec,
            &CancellationToken::new(),
            &(),
            &Redactor::new(&recipe.secrets),
        )
        .await
    }

    fn started(outcome: &Outcome) -> Vec<f64> {
        outcome
            .steps
            .iter()
            .map(|s| s.started_ms.unwrap())
            .collect()
    }

    #[tokio::test]
    async fn steps_run_in_order_on_the_planned_times_without_drift() {
        let clock = FakeClock::new();
        let steps: Vec<_> = (1..=5).map(press).collect();
        let mut exec = Fake {
            clock: Some(&clock),
            // Each step takes 30 ms, which is less than the gap.
            takes: (1..=5).map(|n| (n, ms_(30))).collect(),
            ..Default::default()
        };
        let outcome = play(&recipe(steps), &mut exec, &clock).await;

        assert_eq!(outcome.status, RunStatus::Passed);
        assert_eq!(started(&outcome), [0.0, 100.0, 200.0, 300.0, 400.0]);
        assert!(outcome.steps.iter().all(|s| s.late_ms == 0.0));
        let order: Vec<_> = exec.ran.iter().map(|r| r.0).collect();
        assert_eq!(order, [1, 2, 3, 4, 5]);
        assert_eq!(exec.begun.load(Ordering::SeqCst), 1);
        assert_eq!(exec.finished.load(Ordering::SeqCst), 1);
        assert_eq!(outcome.files, ["recording.webm"]);
    }

    #[tokio::test]
    async fn a_step_never_starts_before_its_planned_time() {
        let clock = FakeClock::new();
        let steps: Vec<_> = (1..=4).map(press).collect();
        let mut exec = Fake {
            clock: Some(&clock),
            ..Default::default()
        };
        let outcome = play(&recipe(steps), &mut exec, &clock).await;
        for s in &outcome.steps {
            assert!(s.started_ms.unwrap() >= s.planned_ms, "{s:?}");
        }
    }

    #[tokio::test]
    async fn the_gap_after_a_launch_counts_from_its_end() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            takes: vec![(1, ms_(1800))],
            ..Default::default()
        };
        let outcome = play(
            &recipe(vec![launch(1), press(2), press(3)]),
            &mut exec,
            &clock,
        )
        .await;
        // The launch took 1.8 s; the next step is 100 ms (the gap) after that.
        assert_eq!(started(&outcome), [0.0, 1900.0, 2000.0]);
        assert_eq!(outcome.steps[1].planned_ms, 1900.0);
        assert_eq!(outcome.steps[1].late_ms, 0.0);
    }

    #[tokio::test]
    async fn at_counts_from_the_start_of_the_repeat_and_after_from_the_previous_start() {
        let clock = FakeClock::new();
        let mut at = press(3);
        at.timing.at = Some(ms_(5000));
        let mut after = press(2);
        after.timing.after = Some(ms_(1000));
        let mut exec = Fake {
            clock: Some(&clock),
            takes: vec![(1, ms_(300))],
            ..Default::default()
        };
        let mut r = recipe(vec![press(1), after, at, press(4)]);
        r.repeat = Repeat {
            times: 2,
            every: Some(Duration::from_secs(20)),
        };
        let outcome = play(&r, &mut exec, &clock).await;
        let planned: Vec<_> = outcome.steps.iter().map(|s| s.planned_ms).collect();
        assert_eq!(
            planned,
            [
                0.0, 1000.0, 5000.0, 5100.0, 20_000.0, 21_000.0, 25_000.0, 25_100.0
            ]
        );
        assert_eq!(outcome.repeats.len(), 2);
        assert_eq!(outcome.repeats[1].planned_ms, 20_000.0);
        assert_eq!(outcome.repeats[1].started_ms, 20_000.0);
    }

    #[tokio::test]
    async fn a_late_step_runs_by_default_and_reports_how_late() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            takes: vec![(1, ms_(450))],
            ..Default::default()
        };
        // Step 1 starts at 0 and takes 450 ms, but the gap is 100 ms: no wait, the
        // step is planned from the START of step 1, so step 2 is 350 ms late.
        let outcome = play(
            &recipe(vec![press(1), press(2), press(3)]),
            &mut exec,
            &clock,
        )
        .await;
        assert_eq!(outcome.status, RunStatus::Passed);
        assert_eq!(outcome.steps[1].planned_ms, 100.0);
        assert_eq!(outcome.steps[1].started_ms, Some(450.0));
        assert_eq!(outcome.steps[1].late_ms, 350.0);
        // No drift: step 3 is planned from the planned start of step 2.
        assert_eq!(outcome.steps[2].planned_ms, 200.0);
        assert_eq!(outcome.steps[2].late_ms, 250.0);
        assert_eq!(outcome.steps[0].late_ms, 0.0);
    }

    #[tokio::test]
    async fn a_step_that_is_a_little_late_is_not_late() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            takes: vec![(1, ms_(150))],
            ..Default::default()
        };
        let mut second = press(2);
        second.on_late = OnLate::Fail;
        // Late by 50 ms, which is within the tolerance: it runs.
        let outcome = play(&recipe(vec![press(1), second]), &mut exec, &clock).await;
        assert_eq!(outcome.status, RunStatus::Passed);
        assert_eq!(outcome.steps[1].late_ms, 50.0);
    }

    #[tokio::test]
    async fn on_late_skip_skips_a_late_step_and_the_clock_goes_on() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            takes: vec![(1, ms_(500))],
            ..Default::default()
        };
        let mut second = press(2);
        second.on_late = OnLate::Skip;
        let outcome = play(&recipe(vec![press(1), second, press(3)]), &mut exec, &clock).await;
        assert_eq!(outcome.status, RunStatus::Passed);
        assert_eq!(outcome.steps[1].status, StepStatus::Skipped);
        assert_eq!(outcome.steps[1].started_ms, None);
        assert_eq!(outcome.steps[1].late_ms, 400.0);
        let ran: Vec<_> = exec.ran.iter().map(|r| r.0).collect();
        assert_eq!(ran, [1, 3]);
        // Step 3 is planned 100 ms after step 2's planned start, so it is late as well,
        // and still runs.
        assert_eq!(outcome.steps[2].planned_ms, 200.0);
    }

    #[tokio::test]
    async fn on_late_fail_stops_the_run_with_a_code() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            takes: vec![(1, ms_(500))],
            ..Default::default()
        };
        let mut second = press(2);
        second.on_late = OnLate::Fail;
        let outcome = play(&recipe(vec![press(1), second, press(3)]), &mut exec, &clock).await;
        assert_eq!(outcome.status, RunStatus::Failed);
        let failure = outcome.failure.unwrap();
        assert_eq!((failure.step, failure.code.as_str()), (2, "step_late"));
        assert_eq!(
            failure.message,
            "the step started 400 ms after its planned time"
        );
        assert_eq!(exec.ran.len(), 1, "step 2 did not run, and step 3 neither");
        assert_eq!(exec.screenshots.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_failing_step_stops_the_run_releases_input_and_takes_a_screenshot() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            fails: vec![(
                2,
                Error::AssertionFailed("nothing shows hunter2-secret".into()),
            )],
            ..Default::default()
        };
        let observer = Seen::default();
        let r = recipe(vec![press(1), press(2), press(3)]);
        let outcome = run(
            &r,
            &clock,
            &mut exec,
            &CancellationToken::new(),
            &observer,
            &Redactor::new(&r.secrets),
        )
        .await;

        assert_eq!(outcome.status, RunStatus::Failed);
        let failure = outcome.failure.as_ref().unwrap();
        assert_eq!(failure.step, 2);
        assert_eq!(failure.repeat, 1);
        assert_eq!(failure.action, "press");
        assert_eq!(failure.code, "assertion_failed");
        assert_eq!(failure.screenshot.as_deref(), Some("failure.png"));
        assert!(!failure.message.contains("hunter2"), "{}", failure.message);
        assert_eq!(outcome.steps.len(), 2, "step 3 never ran");
        assert_eq!(outcome.steps[1].status, StepStatus::Failed);
        assert_eq!(exec.released.load(Ordering::SeqCst), 1);
        assert_eq!(exec.screenshots.load(Ordering::SeqCst), 1);
        assert_eq!(
            exec.finished.load(Ordering::SeqCst),
            1,
            "recordings are finished"
        );
        assert_eq!(
            *observer.0.lock().unwrap(),
            [
                "repeat 1",
                "start 1.1",
                "end 1.1 Passed",
                "start 1.2",
                "end 1.2 Failed"
            ]
        );
    }

    #[tokio::test]
    async fn continue_on_error_goes_on_and_counts_the_failure() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            fails: vec![(1, Error::DesktopClosed)],
            ..Default::default()
        };
        let mut first = press(1);
        first.continue_on_error = true;
        let outcome = play(&recipe(vec![first, press(2)]), &mut exec, &clock).await;
        assert_eq!(outcome.status, RunStatus::Passed);
        assert_eq!(outcome.ignored_failures, 1);
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.steps[0].status, StepStatus::Failed);
        assert!(outcome.steps[0].continued);
        assert_eq!(
            outcome.steps[0].error.as_ref().unwrap().code,
            "desktop_closed"
        );
        assert_eq!(outcome.steps[1].status, StepStatus::Passed);
        assert_eq!(exec.screenshots.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn a_repeat_that_overruns_its_interval_pushes_the_next_one_back_and_never_overlaps() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            // The first step of every repeat takes 25 s. The interval is 20 s.
            takes: vec![(1, Duration::from_secs(25))],
            ..Default::default()
        };
        let mut r = recipe(vec![press(1)]);
        r.repeat = Repeat {
            times: 3,
            every: Some(Duration::from_secs(20)),
        };
        let outcome = play(&r, &mut exec, &clock).await;
        let starts: Vec<_> = outcome.repeats.iter().map(|r| r.started_ms).collect();
        // Repeat 2 is due at 20 s and starts when repeat 1 ends, at 25 s. Repeat 3 is due
        // at 40 s; repeat 2 ended at 50 s, so it starts then.
        assert_eq!(starts, [0.0, 25_000.0, 50_000.0]);
        assert_eq!(outcome.repeats[1].late_ms, 5000.0);
        assert_eq!(outcome.repeats[2].late_ms, 10_000.0);
        // A repeat never starts before the one before has ended.
        for pair in exec.ran.windows(2) {
            assert!(pair[1].2 >= pair[0].2 + Duration::from_secs(25));
        }
    }

    #[tokio::test]
    async fn a_repeat_after_an_overrun_is_on_time_again() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            // Only the first repeat is slow.
            takes: vec![(1, Duration::from_secs(25))],
            takes_repeat: Some(1),
            ..Default::default()
        };
        let mut r = recipe(vec![press(1)]);
        r.repeat = Repeat {
            times: 3,
            every: Some(Duration::from_secs(20)),
        };
        let outcome = play(&r, &mut exec, &clock).await;
        let starts: Vec<_> = outcome.repeats.iter().map(|r| r.started_ms).collect();
        assert_eq!(starts, [0.0, 25_000.0, 40_000.0]);
        assert_eq!(outcome.repeats[2].late_ms, 0.0);
    }

    #[tokio::test]
    async fn a_sleep_holds_the_clock_for_its_length() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            ..Default::default()
        };
        let outcome = play(
            &recipe(vec![
                press(1),
                step(2, Action::Sleep(Duration::from_secs(2))),
                press(3),
            ]),
            &mut exec,
            &clock,
        )
        .await;
        assert_eq!(started(&outcome), [0.0, 100.0, 2200.0]);
        assert_eq!(outcome.steps[1].ended_ms, Some(2100.0));
        let ran: Vec<_> = exec.ran.iter().map(|r| r.0).collect();
        assert_eq!(ran, [1, 3], "a sleep needs no executor");
    }

    #[tokio::test]
    async fn cancelling_in_the_middle_of_a_step_stops_at_once_and_cleans_up() {
        let clock = FakeClock::new();
        let cancel = CancellationToken::new();
        let mut exec = Fake {
            clock: Some(&clock),
            hangs: vec![2],
            cancel_on_hang: Some(cancel.clone()),
            ..Default::default()
        };
        let r = recipe(vec![press(1), press(2), press(3)]);
        let outcome = tokio::time::timeout(
            Duration::from_secs(10),
            run(&r, &clock, &mut exec, &cancel, &(), &Redactor::default()),
        )
        .await
        .expect("a cancel is prompt");
        assert_eq!(outcome.status, RunStatus::Cancelled);
        assert!(outcome.failure.is_none());
        assert_eq!(outcome.steps.last().unwrap().status, StepStatus::Cancelled);
        assert_eq!(exec.ran.len(), 2, "step 3 never started");
        assert_eq!(exec.released.load(Ordering::SeqCst), 1);
        assert_eq!(exec.finished.load(Ordering::SeqCst), 1);
        assert_eq!(exec.screenshots.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cancelling_while_waiting_for_the_next_step_or_in_a_sleep_is_prompt() {
        use crate::recipe::timing::SystemClock;
        // Real clock: the second step is planned an hour away.
        let mut late = press(2);
        late.timing.at = Some(Duration::from_secs(3600));
        for sleeping in [false, true] {
            let steps = if sleeping {
                vec![press(1), step(2, Action::Sleep(Duration::from_secs(3600)))]
            } else {
                vec![press(1), late.clone()]
            };
            let r = recipe(steps);
            // The fake executor needs a fake clock to read the time from.
            let fake = FakeClock::new();
            let mut exec = Fake {
                clock: Some(&fake),
                ..Default::default()
            };
            let cancel = CancellationToken::new();
            let clock = SystemClock::new();
            let canceller = {
                let cancel = cancel.clone();
                async move {
                    tokio::time::sleep(ms_(50)).await;
                    cancel.cancel();
                }
            };
            let began = std::time::Instant::now();
            let redactor = Redactor::default();
            let (outcome, ()) = tokio::join!(
                run(&r, &clock, &mut exec, &cancel, &(), &redactor),
                canceller
            );
            assert_eq!(outcome.status, RunStatus::Cancelled, "sleeping: {sleeping}");
            assert!(began.elapsed() < Duration::from_secs(5));
            assert_eq!(exec.finished.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn a_run_cancelled_before_it_starts_runs_no_step() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            ..Default::default()
        };
        let cancel = CancellationToken::new();
        cancel.cancel();
        let r = recipe(vec![press(1)]);
        let outcome = run(&r, &clock, &mut exec, &cancel, &(), &Redactor::default()).await;
        assert_eq!(outcome.status, RunStatus::Cancelled);
        assert!(exec.ran.is_empty());
        assert_eq!(exec.finished.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_run_that_cannot_begin_is_an_error_and_still_finishes() {
        let clock = FakeClock::new();
        let mut exec = Fake {
            clock: Some(&clock),
            begin_fails: true,
            ..Default::default()
        };
        let outcome = play(&recipe(vec![press(1)]), &mut exec, &clock).await;
        assert_eq!(outcome.status, RunStatus::Error);
        assert_eq!(outcome.error.unwrap().code, "capture_failed");
        assert!(exec.ran.is_empty());
        assert_eq!(exec.finished.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn names_and_errors_never_hold_a_secret() {
        let clock = FakeClock::new();
        let mut named = press(1);
        named.name = Some("type hunter2-secret".into());
        let mut exec = Fake {
            clock: Some(&clock),
            fails: vec![(1, Error::ElementNotFound("text \"hunter2-secret\"".into()))],
            ..Default::default()
        };
        let outcome = play(&recipe(vec![named]), &mut exec, &clock).await;
        let json = serde_json::to_string(&outcome.steps).unwrap();
        assert!(!json.contains("hunter2"), "{json}");
        let failure = outcome.failure.unwrap();
        assert!(!failure.message.contains("hunter2"));
    }
}
