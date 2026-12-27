//! Checks across steps: times that cannot work, recordings that do not pair up, and the
//! limits on the size of a run. Checks of one step alone are in [`super::parse`].

use std::time::Duration;

use super::problem::{Loc, Problem};
use super::schema::{ActionKind, Repeat, StepFacts};
use super::timing::{Planned, schedule};
use super::{MAX_RUN_STEPS, MAX_TOTAL, duration};

/// Adds a problem for everything wrong across the steps. `facts` has the steps whose kind
/// is known, in file order.
pub fn check(
    facts: &[StepFacts],
    every: Duration,
    repeat: Repeat,
    record: bool,
    problems: &mut Vec<Problem>,
) {
    let plan = schedule(facts, every);
    check_times(facts, &plan, problems);
    check_recordings(facts, repeat, record, problems);
    check_size(facts, &plan, repeat, problems);
}

fn check_times(facts: &[StepFacts], plan: &[Planned], problems: &mut Vec<Problem>) {
    for (i, f) in facts.iter().enumerate().skip(1) {
        let Some(at) = f.timing.at else { continue };
        let previous = &plan[i - 1];
        if at < previous.earliest_end {
            let what = if f.timing.at.is_some() && previous.earliest_end > previous.earliest_start {
                "ends"
            } else {
                "starts"
            };
            problems.push(Problem::new(
                Some(f.number),
                "at",
                f.loc,
                format!(
                    "at {} is before step {} {what}, which is at {} or later; steps run in order, so this step could never start on time",
                    duration::format(at),
                    previous.number,
                    duration::format(previous.earliest_end),
                ),
            ));
        }
    }
}

fn check_recordings(
    facts: &[StepFacts],
    repeat: Repeat,
    record: bool,
    problems: &mut Vec<Problem>,
) {
    let mut open: Option<usize> = None;
    for f in facts {
        match f.kind {
            ActionKind::RecordStart => {
                if record {
                    problems.push(Problem::new(
                        Some(f.number),
                        "record_start",
                        f.loc,
                        "`record: true` already records the whole run; remove this step or set `record: false`",
                    ));
                } else if let Some(first) = open {
                    problems.push(Problem::new(
                        Some(f.number),
                        "record_start",
                        f.loc,
                        format!("the recording of step {first} is still running; stop it with record_stop first"),
                    ));
                } else {
                    open = Some(f.number);
                }
            }
            ActionKind::RecordStop => {
                let was_open = open.take().is_some();
                if !was_open {
                    problems.push(Problem::new(
                        Some(f.number),
                        "record_stop",
                        f.loc,
                        "there is no record_start before this step",
                    ));
                }
            }
            _ => {}
        }
    }
    if let Some(first) = open
        && repeat.times > 1
    {
        problems.push(Problem::new(
            Some(first),
            "record_start",
            facts
                .iter()
                .find(|f| f.number == first)
                .map_or(Loc::NONE, |f| f.loc),
            "this recording is never stopped, so the next repeat could not start another; add a record_stop",
        ));
    }
}

fn check_size(facts: &[StepFacts], plan: &[Planned], repeat: Repeat, problems: &mut Vec<Problem>) {
    let steps_in_run = facts.len() * repeat.times as usize;
    if steps_in_run > MAX_RUN_STEPS {
        problems.push(Problem::new(
            None,
            "repeat.times",
            Loc::NONE,
            format!(
                "the run would execute {steps_in_run} steps ({} steps, {} repeats); the limit is {MAX_RUN_STEPS}",
                facts.len(),
                repeat.times
            ),
        ));
    }
    let longest = plan
        .iter()
        .map(|p| p.earliest_end)
        .max()
        .unwrap_or_default();
    let total = longest + repeat.every.unwrap_or_default() * repeat.times.saturating_sub(1);
    if total > MAX_TOTAL {
        problems.push(Problem::new(
            None,
            "steps",
            Loc::NONE,
            format!(
                "the run takes at least {}, and the limit is {}",
                duration::format(total),
                duration::format(MAX_TOTAL)
            ),
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe::schema::Timing;

    const fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn f(
        number: usize,
        kind: ActionKind,
        length: u64,
        after: Option<u64>,
        at: Option<u64>,
    ) -> StepFacts {
        StepFacts {
            number,
            kind,
            length: ms(length),
            timing: Timing {
                after: after.map(ms),
                at: at.map(ms),
            },
            loc: Loc::NONE,
        }
    }

    fn run(facts: &[StepFacts], repeat: Repeat, record: bool) -> Vec<String> {
        let mut problems = Vec::new();
        check(facts, ms(500), repeat, record, &mut problems);
        problems.iter().map(ToString::to_string).collect()
    }

    const ONCE: Repeat = Repeat {
        times: 1,
        every: None,
    };

    #[test]
    fn an_at_before_a_time_that_an_earlier_step_fixes_is_impossible() {
        let steps = [
            f(1, ActionKind::Press, 0, None, Some(8000)),
            f(2, ActionKind::Press, 0, None, Some(5000)),
        ];
        let problems = run(&steps, ONCE, false);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].starts_with("step 2, at"), "{problems:?}");
        assert!(problems[0].contains("5s is before step 1"), "{problems:?}");
    }

    #[test]
    fn after_chains_also_fix_a_time() {
        // Step 2 is planned at 10 s; step 3 wants 5 s.
        let steps = [
            f(1, ActionKind::Press, 0, None, None),
            f(2, ActionKind::Press, 0, Some(10_000), None),
            f(3, ActionKind::Press, 0, None, Some(5000)),
        ];
        assert_eq!(run(&steps, ONCE, false).len(), 1);
    }

    #[test]
    fn a_sleep_fixes_its_end() {
        let steps = [
            f(1, ActionKind::Sleep, 5000, None, None),
            f(2, ActionKind::Press, 0, None, Some(2000)),
        ];
        let problems = run(&steps, ONCE, false);
        assert!(problems[0].contains("before step 1 ends"), "{problems:?}");
    }

    #[test]
    fn a_wait_only_has_a_lower_bound_so_a_later_at_is_fine_and_an_earlier_one_is_not() {
        let ok = [
            f(1, ActionKind::WaitFor, 0, None, None),
            f(2, ActionKind::Press, 0, None, Some(8000)),
        ];
        assert!(run(&ok, ONCE, false).is_empty());
        // Step 2 follows the wait by at least 500 ms, 3 follows it by 1000: an at of
        // 700 ms is before the earliest start of step 2 (500 ms)... but not before 1000.
        let steps = [
            f(1, ActionKind::Launch, 0, None, None),
            f(2, ActionKind::Press, 0, Some(2000), None),
            f(3, ActionKind::Press, 0, None, Some(1000)),
        ];
        assert_eq!(run(&steps, ONCE, false).len(), 1);
    }

    #[test]
    fn equal_times_are_allowed() {
        let steps = [
            f(1, ActionKind::Press, 0, None, Some(1000)),
            f(2, ActionKind::Press, 0, None, Some(1000)),
        ];
        assert!(run(&steps, ONCE, false).is_empty());
    }

    #[test]
    fn a_stop_needs_a_start_before_it() {
        let steps = [
            f(1, ActionKind::RecordStop, 0, None, None),
            f(2, ActionKind::RecordStart, 0, None, None),
            f(3, ActionKind::RecordStop, 0, None, None),
            f(4, ActionKind::RecordStop, 0, None, None),
        ];
        let problems = run(&steps, ONCE, false);
        assert_eq!(problems.len(), 2, "{problems:?}");
        assert!(problems[0].starts_with("step 1"));
        assert!(problems[1].starts_with("step 4"));
    }

    #[test]
    fn a_second_start_needs_the_first_to_be_stopped() {
        let steps = [
            f(1, ActionKind::RecordStart, 0, None, None),
            f(2, ActionKind::RecordStart, 0, None, None),
        ];
        let problems = run(&steps, ONCE, false);
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("step 1 is still running"));
    }

    #[test]
    fn a_start_that_is_never_stopped_is_fine_once_but_not_in_repeats() {
        let steps = [f(1, ActionKind::RecordStart, 0, None, None)];
        assert!(run(&steps, ONCE, false).is_empty());
        let repeated = Repeat {
            times: 2,
            every: Some(ms(10_000)),
        };
        assert_eq!(run(&steps, repeated, false).len(), 1);
    }

    #[test]
    fn a_run_wide_recording_leaves_no_room_for_another() {
        let steps = [f(1, ActionKind::RecordStart, 0, None, None)];
        let problems = run(&steps, ONCE, true);
        assert!(problems[0].contains("record: true"), "{problems:?}");
    }

    #[test]
    fn the_size_of_a_run_is_limited() {
        let steps = [f(1, ActionKind::Press, 0, None, None)];
        let many = Repeat {
            times: 1000,
            every: Some(ms(1)),
        };
        assert!(run(&steps, many, false).is_empty());
        let steps: Vec<_> = (1..=20)
            .map(|n| f(n, ActionKind::Press, 0, None, None))
            .collect();
        let problems = run(&steps, many, false);
        assert!(problems[0].contains("20000 steps"), "{problems:?}");

        let long = [f(1, ActionKind::Sleep, 3_600_001, None, None)];
        let problems = run(&long, ONCE, false);
        assert!(problems[0].contains("at least"), "{problems:?}");
        let slow = Repeat {
            times: 10,
            every: Some(Duration::from_secs(3600)),
        };
        assert_eq!(
            run(&[f(1, ActionKind::Press, 0, None, None)], slow, false).len(),
            1
        );
    }
}
