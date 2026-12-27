//! The planned schedule of a valid recipe, and the answer for an invalid one. Shared by the
//! `recipe_validate` tool and `gnome-desktop-mcp validate`.

use std::time::Duration;

use serde::Serialize;

use super::Problem;
use super::result::ms;
use super::schema::{Recipe, Step};
use super::timing::{Start, schedule};

#[derive(Debug, Serialize)]
pub struct StepPlanOut {
    pub step: usize,
    pub action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Planned start, in ms from the start of the repeat. Absent when the step follows a
    /// step without a fixed length: see `after_end_of`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at_ms: Option<f64>,
    /// The step that this one follows when it ends.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_end_of: Option<usize>,
    /// How long after the end of that step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plus_ms: Option<f64>,
    /// The earliest start: waits count as zero.
    pub earliest_start_ms: f64,
}

#[derive(Debug, Serialize)]
pub struct ValidOut {
    pub valid: bool,
    pub name: String,
    pub steps: usize,
    pub repeats: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repeat_every_ms: Option<f64>,
    pub schedule: Vec<StepPlanOut>,
    /// The earliest end of one repeat.
    pub earliest_end_ms: f64,
}

#[derive(Debug, Serialize)]
pub struct InvalidOut {
    pub valid: bool,
    pub problems: Vec<Problem>,
}

/// The planned schedule of a valid recipe.
pub fn plan(recipe: &Recipe) -> ValidOut {
    let facts: Vec<_> = recipe.steps.iter().map(Step::facts).collect();
    let planned = schedule(&facts, recipe.every);
    let mut end = Duration::ZERO;
    let schedule = planned
        .iter()
        .zip(&recipe.steps)
        .map(|(p, step)| {
            end = end.max(p.earliest_end);
            let (at_ms, after_end_of, plus_ms) = match p.start {
                Start::At(t) => (Some(ms(t)), None, None),
                Start::AfterEnd { step, plus } => (None, Some(step), Some(ms(plus))),
            };
            StepPlanOut {
                step: p.number,
                action: step.action.name(),
                name: step.name.clone(),
                at_ms,
                after_end_of,
                plus_ms,
                earliest_start_ms: ms(p.earliest_start),
            }
        })
        .collect();
    ValidOut {
        valid: true,
        name: recipe.name.clone(),
        steps: recipe.steps.len(),
        repeats: recipe.repeat.times,
        repeat_every_ms: recipe.repeat.every.map(ms),
        schedule,
        earliest_end_ms: ms(end),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn parse(text: &str) -> Recipe {
        crate::recipe::parse(text, &BTreeMap::new()).unwrap()
    }

    #[test]
    fn the_plan_shows_steps_after_a_wait_relative_to_its_end() {
        let recipe = parse(
            "version: 1\nname: p\nevery: 1s\nsteps:\n  - launch: {command: [\"true\"]}\n  - press: Return\n  - sleep: 2s\n  - press: Tab\n",
        );
        let out = plan(&recipe);
        assert_eq!(out.steps, 4);
        assert_eq!(out.schedule[0].at_ms, Some(0.0));
        // The step after a launch counts from the end of the launch.
        assert_eq!(out.schedule[1].at_ms, None);
        assert_eq!(out.schedule[1].after_end_of, Some(1));
        assert_eq!(out.schedule[1].plus_ms, Some(1000.0));
        // The sleep ends 4 s after the launch ends, and the gap of 1 s follows it.
        assert_eq!(out.schedule[3].after_end_of, Some(1));
        assert_eq!(out.schedule[3].plus_ms, Some(5000.0));
        assert!(out.valid);
    }
}
