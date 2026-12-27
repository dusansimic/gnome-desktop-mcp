//! The clock of a recipe. Every rule is a pure function, and the real clock sits behind a
//! trait, so tests run the rules on a fake clock without waiting.
//!
//! The rules (all times are on a monotonic clock, counted from the start of the run):
//!
//! - A planned start comes from planned times, never from "now", so a small delay in one
//!   step does not move the later ones.
//! - `at: T` plans the step at the start of the repeat plus `T`.
//! - Otherwise the step is planned `after` (or the gap `every`) after the previous step.
//!   That is its planned start, except after a `launch`, a `wait_for` or an `assert`, which
//!   have no fixed length: then it is the moment that step ended. After a `sleep` it is the
//!   planned end of the sleep, so a sleep delays what follows, with no drift.
//! - The first step of a repeat is planned at the start of the repeat, or `after` it.
//! - A step that starts more than [`LATE_TOLERANCE`] after its planned time is late.
//!   `on_late` says what then happens. `late_ms` is reported for every step.
//! - A repeat that is still running when the next one is due makes the next one start as
//!   soon as it ends. Repeats never overlap, and the one after is on time again.

use std::future::Future;
use std::sync::OnceLock;
use std::time::Duration;

use tokio::time::Instant;

use super::schema::{ActionKind, OnLate, StepFacts, Timing};

/// Waking up a task takes a moment. A step is late only when it starts later than this
/// after its planned time.
pub const LATE_TOLERANCE: Duration = Duration::from_millis(100);

/// A monotonic clock that counts from the start of the run.
pub trait Clock: Send + Sync {
    /// Starts counting. Called once, just before the first step.
    fn start(&self);
    /// Time since [`Clock::start`].
    fn now(&self) -> Duration;
    /// Waits until the clock shows `at`. Returns at once if it already does. Dropping the
    /// future stops the wait.
    fn sleep_until(&self, at: Duration) -> impl Future<Output = ()> + Send;
}

/// The monotonic clock of the machine.
#[derive(Debug, Default)]
pub struct SystemClock {
    started: OnceLock<Instant>,
}

impl SystemClock {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Clock for SystemClock {
    fn start(&self) {
        let _ = self.started.set(Instant::now());
    }

    fn now(&self) -> Duration {
        self.started.get().map_or(Duration::ZERO, Instant::elapsed)
    }

    async fn sleep_until(&self, at: Duration) {
        if let Some(started) = self.started.get() {
            tokio::time::sleep_until(*started + at).await;
        }
    }
}

/// How the step after this one counts its `after`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Follow {
    /// From the planned start of this step.
    FromStart,
    /// From the moment this step ended: it has no fixed length.
    FromEnd,
    /// From the planned end of this step: a sleep.
    FromPlannedEnd(Duration),
}

pub fn follow(kind: ActionKind, length: Duration) -> Follow {
    match kind {
        ActionKind::Launch | ActionKind::WaitFor | ActionKind::Assert => Follow::FromEnd,
        ActionKind::Sleep => Follow::FromPlannedEnd(length),
        _ => Follow::FromStart,
    }
}

/// Plans the steps of one repeat, one after the other.
#[derive(Debug, Clone)]
pub struct Timeline {
    repeat_start: Duration,
    every: Duration,
    /// Where the gap to the next step counts from. `None` before the first step.
    base: Option<Duration>,
}

impl Timeline {
    pub fn new(repeat_start: Duration, every: Duration) -> Self {
        Self {
            repeat_start,
            every,
            base: None,
        }
    }

    /// The planned start of the next step.
    pub fn plan(&self, timing: Timing) -> Duration {
        if let Some(at) = timing.at {
            return self.repeat_start + at;
        }
        match self.base {
            None => self.repeat_start + timing.after.unwrap_or(Duration::ZERO),
            Some(base) => base + timing.after.unwrap_or(self.every),
        }
    }

    /// Tells the timeline that the step planned at `planned` ended at `ended`.
    pub fn done(&mut self, planned: Duration, follow: Follow, ended: Duration) {
        self.base = Some(match follow {
            Follow::FromStart => planned,
            Follow::FromEnd => ended,
            Follow::FromPlannedEnd(length) => planned + length,
        });
    }
}

/// How late a step starts. Zero if it starts on time or early.
pub fn late_by(planned: Duration, now: Duration) -> Duration {
    now.saturating_sub(planned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Run,
    Skip,
    Fail,
}

pub fn verdict(late: Duration, on_late: OnLate) -> Verdict {
    if late <= LATE_TOLERANCE {
        return Verdict::Run;
    }
    match on_late {
        OnLate::Run => Verdict::Run,
        OnLate::Skip => Verdict::Skip,
        OnLate::Fail => Verdict::Fail,
    }
}

/// When repeat `index` (from 0) is due.
pub fn repeat_due(index: u32, every: Option<Duration>) -> Duration {
    every.unwrap_or(Duration::ZERO) * index
}

/// When a repeat starts: when it is due, or when the one before ended if that is later.
pub fn repeat_start(due: Duration, previous_end: Option<Duration>) -> Duration {
    previous_end.map_or(due, |end| end.max(due))
}

/// Where a step starts in the plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// At this time after the start of the repeat.
    At(Duration),
    /// This long after the end of step `step`, which has no fixed length.
    AfterEnd { step: usize, plus: Duration },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Planned {
    pub number: usize,
    pub start: Start,
    /// The earliest possible start, if every step that has no fixed length ends at once.
    pub earliest_start: Duration,
    /// The earliest possible end: the start plus the length that is known.
    pub earliest_end: Duration,
}

/// The plan of one repeat, before anything runs. A step that follows a step without a fixed
/// length is shown relative to the end of that step.
pub fn schedule(steps: &[StepFacts], every: Duration) -> Vec<Planned> {
    #[derive(Clone, Copy)]
    enum Base {
        Fixed(Duration),
        Floating { step: usize, plus: Duration },
    }
    let add = |base: Base, d: Duration| match base {
        Base::Fixed(t) => Base::Fixed(t + d),
        Base::Floating { step, plus } => Base::Floating {
            step,
            plus: plus + d,
        },
    };
    let mut planned: Vec<Planned> = Vec::with_capacity(steps.len());
    let mut base: Option<Base> = None;
    for facts in steps {
        let start = match (facts.timing.at, base) {
            (Some(at), _) => Base::Fixed(at),
            (None, None) => Base::Fixed(facts.timing.after.unwrap_or(Duration::ZERO)),
            (None, Some(base)) => add(base, facts.timing.after.unwrap_or(every)),
        };
        let earliest_start = match start {
            Base::Fixed(t) => t,
            Base::Floating { step, plus } => {
                planned
                    .iter()
                    .find(|p| p.number == step)
                    .map_or(Duration::ZERO, |p| p.earliest_end)
                    + plus
            }
        };
        planned.push(Planned {
            number: facts.number,
            start: match start {
                Base::Fixed(t) => Start::At(t),
                Base::Floating { step, plus } => Start::AfterEnd { step, plus },
            },
            earliest_start,
            earliest_end: earliest_start + facts.length,
        });
        base = Some(match follow(facts.kind, facts.length) {
            Follow::FromStart => start,
            Follow::FromEnd => Base::Floating {
                step: facts.number,
                plus: Duration::ZERO,
            },
            Follow::FromPlannedEnd(length) => add(start, length),
        });
    }
    planned
}

/// A clock for tests: time moves only when a test or a sleep moves it.
#[cfg(test)]
pub mod fake {
    use std::sync::Mutex;

    use super::*;

    #[derive(Debug, Default)]
    pub struct FakeClock {
        now: Mutex<Duration>,
        /// Every time a sleep was asked for, to check that nothing slept too long.
        pub sleeps: Mutex<Vec<Duration>>,
    }

    impl FakeClock {
        pub fn new() -> Self {
            Self::default()
        }

        /// Time passes, as if a step took this long.
        pub fn advance(&self, by: Duration) {
            *self.now.lock().unwrap() += by;
        }
    }

    impl Clock for FakeClock {
        fn start(&self) {
            *self.now.lock().unwrap() = Duration::ZERO;
        }

        fn now(&self) -> Duration {
            *self.now.lock().unwrap()
        }

        async fn sleep_until(&self, at: Duration) {
            self.sleeps.lock().unwrap().push(at);
            {
                let mut now = self.now.lock().unwrap();
                if at > *now {
                    *now = at;
                }
            }
            tokio::task::yield_now().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::problem::Loc;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn after(d: u64) -> Timing {
        Timing {
            after: Some(ms(d)),
            at: None,
        }
    }

    fn at(d: u64) -> Timing {
        Timing {
            after: None,
            at: Some(ms(d)),
        }
    }

    const NONE: Timing = Timing {
        after: None,
        at: None,
    };

    #[test]
    fn the_first_step_starts_with_the_repeat_and_the_rest_after_the_gap() {
        let mut t = Timeline::new(ms(0), ms(500));
        assert_eq!(t.plan(NONE), ms(0));
        t.done(ms(0), Follow::FromStart, ms(10));
        assert_eq!(t.plan(NONE), ms(500));
        t.done(ms(500), Follow::FromStart, ms(700));
        assert_eq!(t.plan(after(1000)), ms(1500));
    }

    #[test]
    fn a_first_step_can_wait_with_after() {
        let t = Timeline::new(ms(2000), ms(500));
        assert_eq!(t.plan(after(300)), ms(2300));
    }

    #[test]
    fn small_delays_do_not_add_up() {
        // Every step ends 40 ms after it started, and starts 7 ms late. The 100th step
        // is still planned at exactly 99 gaps.
        let mut t = Timeline::new(ms(0), ms(100));
        let mut planned = ms(0);
        for i in 0..100u64 {
            planned = t.plan(NONE);
            assert_eq!(planned, ms(i * 100), "step {i}");
            let started = planned + ms(7);
            t.done(planned, Follow::FromStart, started + ms(40));
        }
        assert_eq!(planned, ms(9900));
    }

    #[test]
    fn at_counts_from_the_start_of_the_repeat() {
        let mut t = Timeline::new(ms(20_000), ms(500));
        assert_eq!(t.plan(at(8000)), ms(28_000));
        t.done(ms(28_000), Follow::FromStart, ms(28_010));
        // The step after an `at` step counts from it.
        assert_eq!(t.plan(NONE), ms(28_500));
    }

    #[test]
    fn after_a_step_without_a_fixed_length_the_clock_starts_at_its_end() {
        let mut t = Timeline::new(ms(0), ms(500));
        t.done(ms(0), follow(ActionKind::Launch, Duration::ZERO), ms(1800));
        assert_eq!(t.plan(NONE), ms(2300));
        t.done(
            ms(2300),
            follow(ActionKind::WaitFor, Duration::ZERO),
            ms(2700),
        );
        assert_eq!(t.plan(after(100)), ms(2800));
        t.done(
            ms(2800),
            follow(ActionKind::Assert, Duration::ZERO),
            ms(2810),
        );
        assert_eq!(t.plan(NONE), ms(3310));
    }

    #[test]
    fn a_step_with_a_fixed_length_does_not_move_the_clock() {
        let mut t = Timeline::new(ms(0), ms(500));
        // A drag that took 5 s: the next step is still planned from the drag's start.
        t.done(ms(0), follow(ActionKind::Drag, Duration::ZERO), ms(5000));
        assert_eq!(t.plan(NONE), ms(500));
    }

    #[test]
    fn after_a_sleep_the_clock_continues_from_its_planned_end() {
        let mut t = Timeline::new(ms(0), ms(500));
        let f = follow(ActionKind::Sleep, ms(2000));
        t.done(ms(0), f, ms(2003));
        assert_eq!(t.plan(NONE), ms(2500));
    }

    #[test]
    fn only_steps_that_start_over_the_tolerance_late_are_late() {
        assert_eq!(late_by(ms(100), ms(130)), ms(30));
        assert_eq!(late_by(ms(100), ms(90)), Duration::ZERO);
        for on_late in [OnLate::Run, OnLate::Skip, OnLate::Fail] {
            assert_eq!(verdict(ms(0), on_late), Verdict::Run);
            assert_eq!(verdict(LATE_TOLERANCE, on_late), Verdict::Run);
        }
        let over = LATE_TOLERANCE + ms(1);
        assert_eq!(verdict(over, OnLate::Run), Verdict::Run);
        assert_eq!(verdict(over, OnLate::Skip), Verdict::Skip);
        assert_eq!(verdict(over, OnLate::Fail), Verdict::Fail);
    }

    #[test]
    fn repeats_are_due_on_a_fixed_grid_and_never_overlap() {
        assert_eq!(repeat_due(0, Some(ms(20_000))), ms(0));
        assert_eq!(repeat_due(2, Some(ms(20_000))), ms(40_000));
        assert_eq!(repeat_due(1, None), ms(0));
        // The first repeat took 25 s of a 20 s interval: the second starts at once, when
        // the first ended.
        assert_eq!(repeat_start(ms(20_000), Some(ms(25_000))), ms(25_000));
        // The third is due at 40 s and is on time again.
        assert_eq!(repeat_start(ms(40_000), Some(ms(30_000))), ms(40_000));
        assert_eq!(repeat_start(ms(0), None), ms(0));
    }

    fn facts(number: usize, kind: ActionKind, length: u64, timing: Timing) -> StepFacts {
        StepFacts {
            number,
            kind,
            length: ms(length),
            timing,
            loc: Loc::NONE,
        }
    }

    #[test]
    fn the_schedule_of_the_example_in_the_spec() {
        let steps = [
            facts(1, ActionKind::Launch, 0, NONE),
            facts(2, ActionKind::WaitFor, 0, NONE),
            facts(3, ActionKind::Click, 0, NONE),
            facts(4, ActionKind::Type, 0, NONE),
            facts(5, ActionKind::Press, 0, after(1000)),
            facts(6, ActionKind::Screenshot, 0, at(8000)),
            facts(7, ActionKind::Assert, 0, NONE),
        ];
        let plan = schedule(&steps, ms(500));
        let starts: Vec<_> = plan.iter().map(|p| p.start).collect();
        assert_eq!(
            starts,
            [
                Start::At(ms(0)),
                Start::AfterEnd {
                    step: 1,
                    plus: ms(500)
                },
                Start::AfterEnd {
                    step: 2,
                    plus: ms(500)
                },
                Start::AfterEnd {
                    step: 2,
                    plus: ms(1000)
                },
                Start::AfterEnd {
                    step: 2,
                    plus: ms(2000)
                },
                Start::At(ms(8000)),
                Start::At(ms(8500)),
            ]
        );
        // With every wait ending at once: 0.5 s for the wait, and 2 s more after it.
        assert_eq!(plan[4].earliest_start, ms(2500));
        assert_eq!(plan[6].earliest_start, ms(8500));
    }

    #[test]
    fn a_sleep_has_a_planned_end_in_the_schedule() {
        let steps = [
            facts(1, ActionKind::Press, 0, NONE),
            facts(2, ActionKind::Sleep, 2000, NONE),
            facts(3, ActionKind::Press, 0, NONE),
        ];
        let plan = schedule(&steps, ms(500));
        assert_eq!(plan[1].start, Start::At(ms(500)));
        assert_eq!(plan[1].earliest_end, ms(2500));
        assert_eq!(plan[2].start, Start::At(ms(3000)));
    }

    #[test]
    fn the_schedule_agrees_with_the_timeline_when_nothing_has_no_fixed_length() {
        let steps = [
            facts(1, ActionKind::Press, 0, NONE),
            facts(2, ActionKind::Sleep, 700, after(100)),
            facts(3, ActionKind::Click, 0, NONE),
            facts(4, ActionKind::Click, 0, at(5000)),
            facts(5, ActionKind::Press, 0, after(0)),
        ];
        let plan = schedule(&steps, ms(250));
        let mut t = Timeline::new(ms(0), ms(250));
        for (s, p) in steps.iter().zip(&plan) {
            let planned = t.plan(s.timing);
            assert_eq!(Start::At(planned), p.start, "step {}", s.number);
            t.done(planned, follow(s.kind, s.length), planned);
        }
    }
}
