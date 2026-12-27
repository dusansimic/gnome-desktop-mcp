//! Turns the YAML tree of a recipe into a [`Recipe`], and collects every problem on the way.
//!
//! Variables are replaced here, when a string value is read, and nowhere else. A value can
//! therefore never add a key or change the shape of the file. Keys are never replaced, and
//! neither are labels (`name`, the name of a screenshot): those end up in results and file
//! names, where a variable value must not appear.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::Duration;

use crate::capture::Rect;
use crate::capture::screenshot::ScreenshotOptions;
use crate::desktop::{AppTarget, Condition, DesktopOptions, Spot};
use crate::error::Error;
use crate::input::{Button, Modifier, TypeMethod, TypeOptions, parse_chord};
use crate::mcp::args::{ScrollUnit, parse_size, scroll_amount};
use crate::ui::{Query, Target};

use super::node::{self, Key, Kind, Node};
use super::problem::{Loc, Problem, Problems};
use super::schema::*;
use super::{
    DEFAULT_WAIT_TIMEOUT, MAX_DELAY, MAX_MOTION, MAX_REPEATS, MAX_STEPS, MAX_TEXT, MAX_WAIT,
    validate, vars,
};

const TOP_KEYS: &str = "version, name, desktop, vars, every, repeat, record, steps";
const STEP_KEYS: &str = "after, at, on_late, continue_on_error, name";
const ELEMENT_KEYS: &str = "role, name, text";

/// Reads a recipe and checks it. `given` are the variables of the caller, which win over
/// those of the file. Every problem is returned, not only the first.
pub fn parse(text: &str, given: &BTreeMap<String, String>) -> Result<Recipe, Problems> {
    parse_with(text, given, &Options::default())
}

/// What the caller allows in a recipe.
#[derive(Debug, Clone, Copy, Default)]
pub struct Options {
    /// `desktop.mode: live` is valid. Only a server started with `--allow-live`, or `run
    /// --allow-live`, may say yes: a recipe can act on the real desktop of the user.
    pub allow_live: bool,
}

/// Like [`parse`], with the permissions of the caller.
pub fn parse_with(
    text: &str,
    given: &BTreeMap<String, String>,
    options: &Options,
) -> Result<Recipe, Problems> {
    let tree = node::parse(text)?;
    let mut parser = Parser {
        allow_live: options.allow_live,
        ..Parser::default()
    };
    let recipe = parser.recipe(&tree, given);
    if parser.problems.is_empty() {
        Ok(recipe.expect("a recipe without problems is complete"))
    } else {
        Err(Problems(parser.problems))
    }
}

/// The entries of a mapping, with a note of which were read.
struct Fields<'n> {
    entries: &'n [(Key, Node)],
    used: Vec<bool>,
    /// `click` for the keys of a click step, empty at the top level.
    path: String,
    loc: Loc,
}

impl<'n> Fields<'n> {
    fn take(&mut self, name: &str) -> Option<(&'n Key, &'n Node)> {
        let at = self.entries.iter().position(|(k, _)| k.name == name)?;
        self.used[at] = true;
        let (key, node) = &self.entries[at];
        Some((key, node))
    }

    fn key(&self, name: &str) -> String {
        if self.path.is_empty() {
            name.to_owned()
        } else {
            format!("{}.{name}", self.path)
        }
    }
}

#[derive(Default)]
struct Parser {
    problems: Vec<Problem>,
    step: Option<usize>,
    /// Variables in force: the values of the file, replaced by those of the caller.
    vars: BTreeMap<String, String>,
    /// Monitor rectangles in logical pixels, once the desktop is known.
    monitors: Vec<Rect>,
    allow_live: bool,
    /// The recipe runs on the live desktop. Its monitors are not known before the run, so
    /// coordinates and regions cannot be checked.
    live: bool,
}

/// What `parse_step` found, also for a step with problems.
struct ParsedStep {
    facts: Option<StepFacts>,
    step: Option<Step>,
}

impl Parser {
    fn err(&mut self, loc: Loc, key: &str, message: impl Into<String>) {
        self.problems
            .push(Problem::new(self.step, key, loc, message));
    }

    // ---- reading mappings ----

    fn fields<'n>(&mut self, node: &'n Node, path: &str, expected: &str) -> Option<Fields<'n>> {
        match &node.kind {
            Kind::Map(entries) => Some(Fields {
                entries,
                used: vec![false; entries.len()],
                path: path.to_owned(),
                loc: node.loc,
            }),
            _ => {
                self.err(
                    node.loc,
                    path,
                    format!("expected {expected}, found {}", node.describe()),
                );
                None
            }
        }
    }

    /// Reports the keys nobody read.
    fn finish(&mut self, fields: Fields<'_>, allowed: &str) {
        for ((key, _), used) in fields.entries.iter().zip(&fields.used) {
            if !used {
                self.err(
                    key.loc,
                    &fields.key(&key.name),
                    format!("unknown key `{}`; the keys here are {allowed}", key.name),
                );
            }
        }
    }

    // ---- reading values ----

    /// Text, with variables replaced.
    fn text(&mut self, node: &Node, key: &str) -> Option<String> {
        match &node.kind {
            Kind::Str(raw) => match vars::substitute(raw, &self.vars) {
                Ok(text) => Some(text),
                Err(errors) => {
                    for e in errors {
                        self.err(node.loc, key, e);
                    }
                    None
                }
            },
            Kind::Int(_) | Kind::Float(_) | Kind::Bool(_) => {
                self.err(
                    node.loc,
                    key,
                    "expected text, found a number or yes/no value; put it in quotes",
                );
                None
            }
            _ => {
                self.err(
                    node.loc,
                    key,
                    format!("expected text, found {}", node.describe()),
                );
                None
            }
        }
    }

    /// Text that is not a variable: it ends up in results and file names.
    fn label(&mut self, node: &Node, key: &str) -> Option<String> {
        let Kind::Str(raw) = &node.kind else {
            self.err(
                node.loc,
                key,
                format!("expected text, found {}", node.describe()),
            );
            return None;
        };
        if vars::has_reference(raw) {
            self.err(
                node.loc,
                key,
                "a label takes no variables, because results and file names must not hold variable values",
            );
            return None;
        }
        Some(raw.replace("$${", "${"))
    }

    fn number(&mut self, node: &Node, key: &str) -> Option<f64> {
        let value = match &node.kind {
            Kind::Int(n) => Some(*n as f64),
            Kind::Float(f) => Some(*f),
            Kind::Str(_) => {
                let text = self.text(node, key)?;
                match text.trim().parse::<f64>() {
                    Ok(v) => Some(v),
                    Err(_) => {
                        self.err(node.loc, key, "expected a number");
                        return None;
                    }
                }
            }
            _ => None,
        };
        match value.filter(|v| v.is_finite()) {
            Some(v) => Some(v),
            None => {
                self.err(
                    node.loc,
                    key,
                    format!("expected a number, found {}", node.describe()),
                );
                None
            }
        }
    }

    fn whole(&mut self, node: &Node, key: &str, min: u64, max: u64) -> Option<u64> {
        let value = self.number(node, key)?;
        if value.fract() != 0.0 || value < min as f64 || value > max as f64 {
            self.err(
                node.loc,
                key,
                format!("must be a whole number from {min} to {max}"),
            );
            return None;
        }
        Some(value as u64)
    }

    fn boolean(&mut self, node: &Node, key: &str) -> Option<bool> {
        match &node.kind {
            Kind::Bool(b) => Some(*b),
            Kind::Str(_) => match self.text(node, key)?.trim() {
                "true" => Some(true),
                "false" => Some(false),
                _ => {
                    self.err(node.loc, key, "expected true or false");
                    None
                }
            },
            _ => {
                self.err(
                    node.loc,
                    key,
                    format!("expected true or false, found {}", node.describe()),
                );
                None
            }
        }
    }

    fn duration(&mut self, node: &Node, key: &str, max: Duration) -> Option<Duration> {
        let text = match &node.kind {
            Kind::Int(_) | Kind::Float(_) => {
                self.err(
                    node.loc,
                    key,
                    "a duration needs a unit: write it as text, such as 500ms, 1.5s or 2m",
                );
                return None;
            }
            _ => self.text(node, key)?,
        };
        match super::duration::parse(&text) {
            Ok(d) if d <= max => Some(d),
            Ok(_) => {
                self.err(
                    node.loc,
                    key,
                    format!(
                        "is longer than the limit of {}",
                        super::duration::format(max)
                    ),
                );
                None
            }
            Err(message) => {
                self.err(node.loc, key, message);
                None
            }
        }
    }

    fn list(&mut self, node: &Node, key: &str) -> Option<Vec<String>> {
        let Kind::Seq(items) = &node.kind else {
            self.err(
                node.loc,
                key,
                format!("expected a list, found {}", node.describe()),
            );
            return None;
        };
        let mut out = Vec::new();
        let mut ok = true;
        for item in items {
            match self.text(item, key) {
                Some(text) => out.push(text),
                None => ok = false,
            }
        }
        ok.then_some(out)
    }

    fn string_map(&mut self, node: &Node, key: &str) -> Option<Vec<(String, String)>> {
        let mut fields = self.fields(node, key, "a mapping of names to values")?;
        let mut out = Vec::new();
        let mut ok = true;
        for (k, v) in fields.entries {
            let path = fields.key(&k.name);
            match self.text(v, &path) {
                Some(text) => out.push((k.name.clone(), text)),
                None => ok = false,
            }
        }
        fields.used.iter_mut().for_each(|u| *u = true);
        ok.then_some(out)
    }

    // ---- the file ----

    fn recipe(&mut self, tree: &Node, given: &BTreeMap<String, String>) -> Option<Recipe> {
        let mut top = self.fields(tree, "", "a mapping with version, name and steps")?;

        // Variables first: everything else may use them.
        if let Some((_, node)) = top.take("vars") {
            self.declare_vars(node, given);
        } else {
            self.vars = BTreeMap::new();
            self.reject_unknown_vars(given, &BTreeSet::new());
        }

        match top.take("version") {
            None => self.err(top.loc, "version", "version is missing; write version: 1"),
            Some((_, node)) => match &node.kind {
                Kind::Int(v) if *v == i64::from(VERSION) => {}
                _ => self.err(
                    node.loc,
                    "version",
                    format!("only version {VERSION} exists; write version: {VERSION}"),
                ),
            },
        }

        let name = match top.take("name") {
            None => {
                self.err(top.loc, "name", "name is missing");
                None
            }
            Some((_, node)) => self.recipe_name(node),
        };

        let desktop = match top.take("desktop") {
            Some((_, node)) => self.desktop(node),
            None => Some(DesktopOptions::default()),
        };
        let live = self.live;
        let default_options = DesktopOptions::default();
        let options = desktop.as_ref().unwrap_or(&default_options);
        self.monitors = if live {
            Vec::new()
        } else {
            options
                .logical_layout()
                .into_iter()
                .map(|(x, y, w, h)| Rect::new(x, y, w, h))
                .collect()
        };

        let every = match top.take("every") {
            Some((_, node)) => self.duration(node, "every", MAX_DELAY),
            None => Some(DEFAULT_EVERY),
        };
        let repeat = match top.take("repeat") {
            Some((_, node)) => self.repeat(node),
            None => Some(Repeat::default()),
        };
        let record = match top.take("record") {
            Some((_, node)) => self.boolean(node, "record"),
            None => Some(false),
        };

        let steps = match top.take("steps") {
            None => {
                self.err(top.loc, "steps", "steps is missing");
                Vec::new()
            }
            Some((_, node)) => self.steps(node),
        };
        self.finish(top, TOP_KEYS);

        let facts: Vec<StepFacts> = steps.iter().filter_map(|s| s.facts).collect();
        if let (Some(every), Some(repeat), Some(record)) = (every, repeat, record) {
            let mut found = Vec::new();
            validate::check(&facts, every, repeat, record, &mut found);
            self.problems.extend(found);
        }

        let steps: Option<Vec<Step>> = steps.into_iter().map(|s| s.step).collect();
        let mut secrets: Vec<String> = self.vars.values().cloned().collect();
        if let Some(steps) = &steps {
            for step in steps {
                if let Action::Type { text, .. } = &step.action {
                    secrets.push(text.clone());
                }
            }
        }
        secrets.retain(|s| !s.is_empty());
        secrets.sort();
        secrets.dedup();
        Some(Recipe {
            name: name?,
            desktop: desktop?,
            live,
            every: every?,
            repeat: repeat?,
            record: record?,
            steps: steps?,
            secrets,
        })
    }

    fn recipe_name(&mut self, node: &Node) -> Option<String> {
        let name = self.label(node, "name")?;
        let safe = !name.is_empty()
            && name.len() <= 64
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if safe {
            Some(name)
        } else {
            self.err(
                node.loc,
                "name",
                "the name is used as a folder name: use 1 to 64 letters, digits, `.`, `_` or `-`, not starting with a dot",
            );
            None
        }
    }

    fn declare_vars(&mut self, node: &Node, given: &BTreeMap<String, String>) {
        let Some(fields) = self.fields(node, "vars", "a mapping of names to values") else {
            return;
        };
        let mut declared = BTreeSet::new();
        for (k, v) in fields.entries {
            let path = format!("vars.{}", k.name);
            if !vars::is_name(&k.name) {
                self.err(
                    k.loc,
                    &path,
                    "a variable name uses letters, digits and _, and does not start with a digit",
                );
                continue;
            }
            declared.insert(k.name.clone());
            // The values of the file are literal: no variables inside variables.
            let value = match &v.kind {
                Kind::Str(s) => Some(s.clone()),
                Kind::Int(n) => Some(n.to_string()),
                Kind::Bool(b) => Some(b.to_string()),
                Kind::Null => None,
                Kind::Float(_) => {
                    self.err(
                        v.loc,
                        &path,
                        "a decimal number is ambiguous; put it in quotes",
                    );
                    continue;
                }
                _ => {
                    self.err(
                        v.loc,
                        &path,
                        format!("expected text, found {}", v.describe()),
                    );
                    continue;
                }
            };
            match (given.get(&k.name), value) {
                (Some(g), _) => {
                    self.vars.insert(k.name.clone(), g.clone());
                }
                (None, Some(value)) => {
                    self.vars.insert(k.name.clone(), value);
                }
                (None, None) => self.err(
                    k.loc,
                    &path,
                    format!(
                        "the variable {} has no value; give it with --var {}=VALUE",
                        k.name, k.name
                    ),
                ),
            }
        }
        self.reject_unknown_vars(given, &declared);
    }

    fn reject_unknown_vars(
        &mut self,
        given: &BTreeMap<String, String>,
        declared: &BTreeSet<String>,
    ) {
        for name in given.keys() {
            if !declared.contains(name) {
                self.err(
                    Loc::NONE,
                    &format!("vars.{name}"),
                    format!(
                        "the variable {name} was given, but the file does not declare it in `vars`"
                    ),
                );
            }
        }
    }

    fn desktop(&mut self, node: &Node) -> Option<DesktopOptions> {
        let mut f = self.fields(node, "desktop", "a mapping")?;
        let mut options = DesktopOptions::default();
        let mut ok = true;
        if let Some((_, n)) = f.take("mode") {
            match &n.kind {
                Kind::Str(m) if m == "isolated" => {}
                Kind::Str(m) if m == "live" && self.allow_live => self.live = true,
                Kind::Str(m) if m == "live" => {
                    ok = false;
                    self.err(
                        n.loc,
                        "desktop.mode",
                        "live mode is not allowed here. It acts on the real desktop of the user, so the server must be started with --allow-live (for the command line: `run --allow-live`). Only the user can add the flag",
                    );
                }
                _ => {
                    ok = false;
                    self.err(n.loc, "desktop.mode", "the modes are isolated and live");
                }
            }
        }
        if self.live {
            // The live desktop is the session of the user: nothing of it is set.
            for key in ["size", "scale", "layouts", "env", "notifications"] {
                if let Some((_, n)) = f.take(key) {
                    ok = false;
                    self.err(
                        n.loc,
                        &format!("desktop.{key}"),
                        format!("{key} cannot be set in live mode: the live desktop is the session of the user, and it is not changed"),
                    );
                }
            }
        }
        if let Some((_, n)) = f.take("size")
            && let Some(text) = self.text(n, "desktop.size")
        {
            match parse_size(&text) {
                Ok(size) => options.monitors = vec![size],
                Err(e) => {
                    ok = false;
                    self.err(n.loc, "desktop.size", invalid_message(&e));
                }
            }
        }
        if let Some((_, n)) = f.take("scale") {
            match self.number(n, "desktop.scale") {
                Some(scale) => options.scale = scale,
                None => ok = false,
            }
        }
        if let Some((_, n)) = f.take("layouts") {
            match self.list(n, "desktop.layouts") {
                Some(layouts) => options.keyboard_layouts = layouts,
                None => ok = false,
            }
        }
        if let Some((_, n)) = f.take("env") {
            match self.string_map(n, "desktop.env") {
                Some(env) => options.env = env,
                None => ok = false,
            }
        }
        if let Some((_, n)) = f.take("notifications") {
            match self.boolean(n, "desktop.notifications") {
                Some(on) => options.notifications = on,
                None => ok = false,
            }
        }
        self.finish(f, "mode, size, scale, layouts, env, notifications");
        if ok && let Err(e) = options.validate() {
            ok = false;
            self.err(node.loc, "desktop", invalid_message(&e));
        }
        ok.then_some(options)
    }

    fn repeat(&mut self, node: &Node) -> Option<Repeat> {
        let mut f = self.fields(node, "repeat", "a mapping with times and every")?;
        let mut ok = true;
        let times = match f.take("times") {
            Some((_, n)) => {
                let t = self.whole(n, "repeat.times", 1, u64::from(MAX_REPEATS));
                ok &= t.is_some();
                t.map(|t| t as u32)
            }
            None => {
                self.err(f.loc, "repeat.times", "times is missing");
                ok = false;
                None
            }
        };
        let every = match f.take("every") {
            Some((_, n)) => {
                let e = self.duration(n, "repeat.every", MAX_DELAY);
                ok &= e.is_some();
                e
            }
            None => None,
        };
        if ok && times.is_some_and(|t| t > 1) && every.is_none() {
            self.err(
                f.loc,
                "repeat.every",
                "every is missing; it is the time between the starts of two repeats",
            );
            ok = false;
        }
        self.finish(f, "times, every");
        ok.then(|| Repeat {
            times: times.unwrap_or(1),
            every,
        })
    }

    // ---- steps ----

    fn steps(&mut self, node: &Node) -> Vec<ParsedStep> {
        let Kind::Seq(items) = &node.kind else {
            self.err(
                node.loc,
                "steps",
                format!("expected a list of steps, found {}", node.describe()),
            );
            return Vec::new();
        };
        if items.is_empty() {
            self.err(node.loc, "steps", "there are no steps");
        }
        if items.len() > MAX_STEPS {
            self.err(
                node.loc,
                "steps",
                format!(
                    "a recipe has at most {MAX_STEPS} steps; this one has {}",
                    items.len()
                ),
            );
            return Vec::new();
        }
        let parsed = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                self.step = Some(i + 1);
                self.parse_step(item, i + 1)
            })
            .collect();
        self.step = None;
        parsed
    }

    fn parse_step(&mut self, node: &Node, number: usize) -> ParsedStep {
        let broken = ParsedStep {
            facts: None,
            step: None,
        };
        let Some(mut f) = self.fields(node, "", "a mapping with one action, such as click or type")
        else {
            return broken;
        };
        let mut ok = true;

        let name = match f.take("name") {
            Some((_, n)) => {
                let name = self.label(n, "name");
                ok &= name.is_some();
                name
            }
            None => None,
        };
        let mut timing = Timing::default();
        let mut at_loc = node.loc;
        if let Some((_, n)) = f.take("after") {
            timing.after = self.duration(n, "after", MAX_DELAY);
            ok &= timing.after.is_some();
        }
        if let Some((k, n)) = f.take("at") {
            at_loc = k.loc;
            timing.at = self.duration(n, "at", MAX_DELAY);
            ok &= timing.at.is_some();
        }
        if f.entries.iter().any(|(k, _)| k.name == "after")
            && f.entries.iter().any(|(k, _)| k.name == "at")
        {
            self.err(at_loc, "at", "give at or after, not both");
            ok = false;
        }
        let on_late = match f.take("on_late") {
            Some((_, n)) => match self.text(n, "on_late").as_deref() {
                Some("run") => OnLate::Run,
                Some("skip") => OnLate::Skip,
                Some("fail") => OnLate::Fail,
                other => {
                    if other.is_some() {
                        self.err(n.loc, "on_late", "must be run, skip or fail");
                    }
                    ok = false;
                    OnLate::Run
                }
            },
            None => OnLate::Run,
        };
        let continue_on_error = match f.take("continue_on_error") {
            Some((_, n)) => {
                let b = self.boolean(n, "continue_on_error");
                ok &= b.is_some();
                b.unwrap_or(false)
            }
            None => false,
        };

        // The action: exactly one of the action keys.
        let action_keys: Vec<(ActionKind, &Key, &Node)> = f
            .entries
            .iter()
            .filter_map(|(k, n)| Some((ActionKind::from_name(&k.name)?, k, n)))
            .collect();
        for (kind, ..) in &action_keys {
            f.take(kind.name());
        }
        let mut loc = node.loc;
        let (kind, action) = match action_keys.as_slice() {
            [] => {
                // A key that is no action is reported below, with the list of actions.
                let unknown = f.entries.iter().zip(&f.used).any(|(_, used)| !used);
                if !unknown {
                    let all: Vec<_> = ActionKind::ALL.iter().map(|k| k.name()).collect();
                    self.err(
                        node.loc,
                        "",
                        format!("the step has no action; use one of {}", all.join(", ")),
                    );
                }
                (None, None)
            }
            [(kind, key, body)] => {
                loc = key.loc;
                (Some(*kind), self.action(*kind, body))
            }
            [(kind, ..), rest @ ..] => {
                let others: Vec<_> = rest.iter().map(|(k, ..)| k.name()).collect();
                self.err(
                    node.loc,
                    "",
                    format!(
                        "the step has more than one action ({} and {}); a step does one thing",
                        kind.name(),
                        others.join(", ")
                    ),
                );
                (Some(*kind), None)
            }
        };
        self.finish(
            f,
            &format!(
                "{STEP_KEYS}, and one action: {}",
                ActionKind::ALL.map(ActionKind::name).join(", ")
            ),
        );

        let length = match &action {
            Some(Action::Sleep(d)) => *d,
            _ => Duration::ZERO,
        };
        let facts = kind.map(|kind| StepFacts {
            number,
            kind,
            length,
            timing,
            loc: at_loc,
        });
        let step = match (ok, action) {
            (true, Some(action)) => Some(Step {
                number,
                name,
                action,
                timing,
                on_late,
                continue_on_error,
                loc,
            }),
            _ => None,
        };
        ParsedStep { facts, step }
    }

    fn action(&mut self, kind: ActionKind, node: &Node) -> Option<Action> {
        let key = kind.name();
        match kind {
            ActionKind::Launch => self.launch(node),
            ActionKind::Activate => self.window_match(node, key).map(Action::Activate),
            ActionKind::Move => self.move_action(node),
            ActionKind::Click => self.click(node),
            ActionKind::Drag => self.drag(node),
            ActionKind::Scroll => self.scroll(node),
            ActionKind::Type => self.type_action(node),
            ActionKind::Press => self.press(node),
            ActionKind::Screenshot => self.screenshot(node),
            ActionKind::RecordStart => self.record_start(node),
            ActionKind::RecordStop => self.record_stop(node),
            ActionKind::WaitFor => self
                .wait(node, "wait_for", DEFAULT_WAIT_TIMEOUT)
                .map(Action::WaitFor),
            ActionKind::Assert => self
                .wait(node, "assert", super::DEFAULT_ASSERT_TIMEOUT)
                .map(Action::Assert),
            ActionKind::Sleep => {
                let d = self.duration(node, "sleep", MAX_DELAY)?;
                Some(Action::Sleep(d))
            }
        }
    }

    fn launch(&mut self, node: &Node) -> Option<Action> {
        let mut f = self.fields(node, "launch", "a mapping with app_id or command")?;
        let mut ok = true;
        let app_id = f.take("app_id").and_then(|(_, n)| {
            let t = self.text(n, "launch.app_id");
            if t.as_deref() == Some("") {
                self.err(n.loc, "launch.app_id", "is empty");
                return None;
            }
            t
        });
        let command = f.take("command").and_then(|(_, n)| {
            let list = self.list(n, "launch.command")?;
            if list.first().is_none_or(String::is_empty) {
                self.err(n.loc, "launch.command", "needs a program as its first item");
                return None;
            }
            Some(list)
        });
        let given = f.entries.iter().any(|(k, _)| k.name == "app_id")
            || f.entries.iter().any(|(k, _)| k.name == "command");
        let target = match (app_id, command) {
            (Some(id), None) => Some(AppTarget::Id(id)),
            (None, Some(command)) => Some(AppTarget::Command(command)),
            (Some(_), Some(_)) => {
                self.err(f.loc, "launch", "give app_id or command, not both");
                None
            }
            (None, None) => {
                if !given {
                    self.err(f.loc, "launch", "give app_id or command");
                }
                None
            }
        };
        ok &= target.is_some();
        let cwd = match f.take("cwd") {
            Some((_, n)) => match self.text(n, "launch.cwd") {
                Some(cwd) if cwd.starts_with('/') => Some(PathBuf::from(cwd)),
                Some(_) => {
                    self.err(n.loc, "launch.cwd", "must be an absolute path");
                    ok = false;
                    None
                }
                None => {
                    ok = false;
                    None
                }
            },
            None => None,
        };
        let env = match f.take("env") {
            Some((_, n)) => {
                let env = self.string_map(n, "launch.env");
                if let Some(env) = &env
                    && let Err(e) = crate::desktop::check_env(env)
                {
                    self.err(n.loc, "launch.env", invalid_message(&e));
                    ok = false;
                }
                ok &= env.is_some();
                env.unwrap_or_default()
            }
            None => Vec::new(),
        };
        self.finish(f, "app_id, command, cwd, env");
        ok.then(|| Action::Launch {
            target: target.expect("checked"),
            cwd,
            env,
        })
    }

    /// A title or an app id, as `"Text Editor"` or `{ title: ..., app_id: ... }`.
    fn window_match(&mut self, node: &Node, key: &str) -> Option<WindowMatch> {
        let (title, app_id) = match &node.kind {
            Kind::Map(_) => {
                let mut f = self.fields(node, key, "a title or a mapping with title and app_id")?;
                let title = f
                    .take("title")
                    .and_then(|(_, n)| self.text(n, &f.key("title")));
                let app_id = f
                    .take("app_id")
                    .and_then(|(_, n)| self.text(n, &f.key("app_id")));
                self.finish(f, "title, app_id");
                (title, app_id)
            }
            _ => (self.text(node, key), None),
        };
        if title.is_none() && app_id.is_none() {
            // A problem was reported already, unless both keys are missing.
            if matches!(node.kind, Kind::Map(_)) {
                self.err(node.loc, key, "give a title or an app_id");
            }
            return None;
        }
        if title.as_deref() == Some("") || app_id.as_deref() == Some("") {
            self.err(node.loc, key, "the title or app id is empty");
            return None;
        }
        Some(WindowMatch { title, app_id })
    }

    /// `x` and `y`, or `element`, from the keys of one mapping.
    fn spot(&mut self, f: &mut Fields<'_>, allow_none: bool) -> Result<Option<Spot>, ()> {
        let x = f.take("x");
        let y = f.take("y");
        let element = f.take("element");
        match (x, y, element) {
            (Some((_, xn)), Some((_, yn)), None) => {
                let (kx, ky) = (f.key("x"), f.key("y"));
                let x = self.coordinate(xn, &kx, true);
                let y = self.coordinate(yn, &ky, false);
                match (x, y) {
                    (Some(x), Some(y)) => Ok(Some(Spot::Point {
                        x,
                        y,
                        shot_id: None,
                    })),
                    _ => Err(()),
                }
            }
            (None, None, Some((_, node))) => {
                let target = self.element_target(node, &f.key("element"))?;
                Ok(Some(Spot::Element(target)))
            }
            (None, None, None) if allow_none => Ok(None),
            (None, None, None) => {
                self.err(f.loc, &f.path.clone(), "give x and y, or an element");
                Err(())
            }
            (Some(_), Some(_), Some(_)) => {
                self.err(
                    f.loc,
                    &f.path.clone(),
                    "give x and y, or an element, not both",
                );
                Err(())
            }
            _ => {
                self.err(f.loc, &f.path.clone(), "give both x and y");
                Err(())
            }
        }
    }

    /// One coordinate, which must lie on the desktop.
    fn coordinate(&mut self, node: &Node, key: &str, horizontal: bool) -> Option<f64> {
        let v = self.number(node, key)?;
        if self.live {
            // The monitors are known only when the desktop is open. They can have negative
            // origins, and then negative coordinates are valid.
            return Some(v);
        }
        let limit = self
            .monitors
            .iter()
            .map(|m| {
                if horizontal {
                    m.x + m.width
                } else {
                    m.y + m.height
                }
            })
            .max()
            .map_or(f64::INFINITY, f64::from);
        if v < 0.0 || v >= limit {
            let name = if horizontal { "x" } else { "y" };
            self.err(
                node.loc,
                key,
                format!(
                    "{name} is {v}, outside the desktop of the recipe (0 up to {limit} excluded)"
                ),
            );
            return None;
        }
        Some(v)
    }

    fn element_target(&mut self, node: &Node, key: &str) -> Result<Target, ()> {
        let spec = self.element(node, key, false).ok_or(())?;
        Ok(Target::Query(spec.query))
    }

    /// An element by `role`, `name` and `text`; with `contains` where a text is waited for.
    fn element(&mut self, node: &Node, key: &str, allow_contains: bool) -> Option<ElementSpec> {
        let mut f = self.fields(node, key, "a mapping with role, name or text")?;
        let mut ok = true;
        let mut query = Query::default();
        for (name, slot) in [
            ("role", &mut query.role),
            ("name", &mut query.name),
            ("text", &mut query.text),
        ] {
            if let Some((_, n)) = f.take(name) {
                match self.text(n, &f.key(name)) {
                    Some(t) => *slot = Some(t),
                    None => ok = false,
                }
            }
        }
        let contains = match f.take("contains") {
            Some((_, n)) if allow_contains => {
                let c = self.text(n, &f.key("contains"));
                ok &= c.is_some();
                c
            }
            Some((k, _)) => {
                self.err(
                    k.loc,
                    &f.key("contains"),
                    "contains is only for wait_for and assert; use text here",
                );
                ok = false;
                None
            }
            None => None,
        };
        for hidden in ["window_id", "id"] {
            if let Some((k, _)) = f.take(hidden) {
                self.err(
                    k.loc,
                    &f.key(hidden),
                    "window and element ids are not known when a recipe is written; use role, name and text",
                );
                ok = false;
            }
        }
        let allowed = if allow_contains {
            format!("{ELEMENT_KEYS}, contains")
        } else {
            ELEMENT_KEYS.to_owned()
        };
        self.finish(f, &allowed);
        if !ok {
            return None;
        }
        if contains.is_some() {
            if query.text.is_some() {
                self.err(node.loc, key, "give text or contains, not both");
                return None;
            }
            if query.role.is_none() && query.name.is_none() {
                self.err(
                    node.loc,
                    key,
                    "contains needs a role or a name to say which element",
                );
                return None;
            }
            if let Err(e) = query.compile(false) {
                self.err(node.loc, key, invalid_message(&e));
                return None;
            }
        } else if let Err(e) = query.validate_for_target() {
            self.err(node.loc, key, invalid_message(&e));
            return None;
        }
        Some(ElementSpec { query, contains })
    }

    fn move_action(&mut self, node: &Node) -> Option<Action> {
        let mut f = self.fields(node, "move", "a mapping with x and y, or an element")?;
        let spot = self.spot(&mut f, false).ok().flatten();
        let duration = match f.take("duration") {
            Some((_, n)) => self.duration(n, "move.duration", MAX_MOTION),
            None => None,
        };
        let bad_duration =
            f.entries.iter().any(|(k, _)| k.name == "duration") && duration.is_none();
        self.finish(f, "x, y, element, duration");
        (!bad_duration).then_some(())?;
        Some(Action::Move {
            spot: spot?,
            duration,
        })
    }

    fn button(&mut self, f: &mut Fields<'_>) -> Result<Button, ()> {
        let Some((_, n)) = f.take("button") else {
            return Ok(Button::Left);
        };
        match self.text(n, &f.key("button")).as_deref() {
            Some("left") => Ok(Button::Left),
            Some("right") => Ok(Button::Right),
            Some("middle") => Ok(Button::Middle),
            Some(_) => {
                self.err(n.loc, &f.key("button"), "must be left, right or middle");
                Err(())
            }
            None => Err(()),
        }
    }

    fn click(&mut self, node: &Node) -> Option<Action> {
        let mut f = self.fields(node, "click", "a mapping with x and y, or an element")?;
        let spot = self.spot(&mut f, false);
        let button = self.button(&mut f);
        let mut ok = spot.is_ok() && button.is_ok();
        let count = match f.take("count") {
            Some((_, n)) => match self.whole(n, "click.count", 1, 3) {
                Some(c) => c as u32,
                None => {
                    ok = false;
                    1
                }
            },
            None => 1,
        };
        let mut modifiers = Vec::new();
        if let Some((_, n)) = f.take("modifiers") {
            match self.list(n, "click.modifiers") {
                Some(names) => {
                    for name in names {
                        match Modifier::parse(&name) {
                            Some(m) => modifiers.push(m),
                            None => {
                                self.err(
                                    n.loc,
                                    "click.modifiers",
                                    "modifiers are ctrl, shift, alt, super and altgr",
                                );
                                ok = false;
                            }
                        }
                    }
                }
                None => ok = false,
            }
        }
        self.finish(f, "x, y, element, button, count, modifiers");
        ok.then(|| Action::Click {
            spot: spot.ok().flatten().expect("checked"),
            button: button.expect("checked"),
            count,
            modifiers,
        })
    }

    fn drag(&mut self, node: &Node) -> Option<Action> {
        let mut f = self.fields(node, "drag", "a mapping with from and to")?;
        let mut ends = Vec::new();
        for end in ["from", "to"] {
            match f.take(end) {
                Some((_, n)) => {
                    let path = f.key(end);
                    let spot = self
                        .fields(n, &path, "a mapping with x and y, or an element")
                        .map(|mut ef| {
                            let spot = self.spot(&mut ef, false);
                            self.finish(ef, "x, y, element");
                            spot
                        });
                    ends.push(spot.and_then(Result::ok).flatten());
                }
                None => {
                    self.err(f.loc, &f.key(end), format!("{end} is missing"));
                    ends.push(None);
                }
            }
        }
        let button = self.button(&mut f);
        let duration = match f.take("duration") {
            Some((_, n)) => self.duration(n, "drag.duration", MAX_MOTION),
            None => Some(Duration::from_millis(500)),
        };
        self.finish(f, "from, to, button, duration");
        let mut ends = ends.into_iter();
        Some(Action::Drag {
            from: ends.next()??,
            to: ends.next()??,
            button: button.ok()?,
            duration: duration?,
        })
    }

    fn scroll(&mut self, node: &Node) -> Option<Action> {
        let mut f = self.fields(node, "scroll", "a mapping with dx or dy")?;
        let spot = self.spot(&mut f, true);
        let mut ok = spot.is_ok();
        let mut amount = |p: &mut Self, f: &mut Fields<'_>, name: &str| -> f64 {
            match f.take(name) {
                Some((_, n)) => match p.number(n, &f.key(name)) {
                    Some(v) => v,
                    None => {
                        ok = false;
                        0.0
                    }
                },
                None => 0.0,
            }
        };
        let dx = amount(self, &mut f, "dx");
        let dy = amount(self, &mut f, "dy");
        let unit = match f.take("unit") {
            Some((_, n)) => match self.text(n, "scroll.unit").as_deref() {
                Some("steps") => ScrollUnit::Steps,
                Some("pixels") => ScrollUnit::Pixels,
                other => {
                    if other.is_some() {
                        self.err(n.loc, "scroll.unit", "must be steps or pixels");
                    }
                    ok = false;
                    ScrollUnit::Steps
                }
            },
            None => ScrollUnit::Steps,
        };
        let loc = f.loc;
        self.finish(f, "x, y, element, dx, dy, unit");
        if !ok {
            return None;
        }
        match scroll_amount(dx, dy, unit) {
            Ok(amount) => Some(Action::Scroll {
                spot: spot.ok()?,
                amount,
            }),
            Err(e) => {
                self.err(loc, "scroll", invalid_message(&e));
                None
            }
        }
    }

    fn type_action(&mut self, node: &Node) -> Option<Action> {
        let (text, options) = match &node.kind {
            Kind::Map(_) => {
                let mut f = self.fields(node, "type", "text or a mapping with text")?;
                let text = match f.take("text") {
                    Some((_, n)) => self.text(n, "type.text"),
                    None => {
                        self.err(f.loc, "type.text", "text is missing");
                        None
                    }
                };
                let mut options = TypeOptions::default();
                let mut ok = true;
                if let Some((_, n)) = f.take("method") {
                    match self.text(n, "type.method").as_deref() {
                        Some("auto") => options.method = TypeMethod::Auto,
                        Some("keys") => options.method = TypeMethod::Keys,
                        Some("paste") => options.method = TypeMethod::Paste,
                        other => {
                            if other.is_some() {
                                self.err(n.loc, "type.method", "must be auto, keys or paste");
                            }
                            ok = false;
                        }
                    }
                }
                if let Some((_, n)) = f.take("terminal") {
                    match self.boolean(n, "type.terminal") {
                        Some(t) => options.terminal = t,
                        None => ok = false,
                    }
                }
                self.finish(f, "text, method, terminal");
                (text.filter(|_| ok), options)
            }
            _ => (self.text(node, "type"), TypeOptions::default()),
        };
        let text = text?;
        if text.is_empty() {
            self.err(node.loc, "type", "the text is empty");
            return None;
        }
        if text.chars().count() > MAX_TEXT {
            self.err(
                node.loc,
                "type",
                format!("the text has more than {MAX_TEXT} characters"),
            );
            return None;
        }
        Some(Action::Type { text, options })
    }

    fn press(&mut self, node: &Node) -> Option<Action> {
        let key = self.text(node, "press")?;
        match parse_chord(&key) {
            Ok(_) => Some(Action::Press(key)),
            Err(Error::InvalidKey { reason, .. }) => {
                self.err(node.loc, "press", format!("not a key or chord: {reason}"));
                None
            }
            Err(e) => {
                self.err(node.loc, "press", e.to_string());
                None
            }
        }
    }

    fn screenshot(&mut self, node: &Node) -> Option<Action> {
        let default = "screenshot".to_owned();
        let (name, window, region, full, settle) = match &node.kind {
            Kind::Null => (default, None, None, false, true),
            Kind::Str(_) => (
                self.screenshot_name(node, "screenshot")?,
                None,
                None,
                false,
                true,
            ),
            _ => {
                let mut f = self.fields(node, "screenshot", "a name or a mapping")?;
                let mut ok = true;
                let name = match f.take("name") {
                    Some((_, n)) => {
                        let name = self.screenshot_name(n, "screenshot.name");
                        ok &= name.is_some();
                        name.unwrap_or_default()
                    }
                    None => default,
                };
                let window = f
                    .take("window")
                    .map(|(_, n)| self.window_match(n, "screenshot.window"));
                if window.as_ref().is_some_and(Option::is_none) {
                    ok = false;
                }
                let region = match f.take("region") {
                    Some((_, n)) => {
                        let r = self.region(n);
                        ok &= r.is_some();
                        r
                    }
                    None => None,
                };
                let mut flag = |p: &mut Self, f: &mut Fields<'_>, name: &str, default: bool| match f
                    .take(name)
                {
                    Some((_, n)) => p.boolean(n, &f.key(name)).unwrap_or_else(|| {
                        ok = false;
                        default
                    }),
                    None => default,
                };
                let full = flag(self, &mut f, "full", false);
                let settle = flag(self, &mut f, "settle", true);
                if window.as_ref().is_some_and(Option::is_some) && region.is_some() {
                    self.err(f.loc, "screenshot", "give window or region, not both");
                    ok = false;
                }
                self.finish(f, "name, window, region, full, settle");
                if !ok {
                    return None;
                }
                (name, window.flatten(), region, full, settle)
            }
        };
        Some(Action::Screenshot {
            name,
            window,
            options: ScreenshotOptions {
                monitor: None,
                window: None,
                region,
                settle,
                full,
            },
        })
    }

    /// Part of a file name: letters, digits, `.`, `_`, `-`.
    fn screenshot_name(&mut self, node: &Node, key: &str) -> Option<String> {
        let name = self.label(node, key)?;
        let safe = !name.is_empty()
            && name.len() <= 64
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c));
        if safe {
            Some(name)
        } else {
            self.err(
                node.loc,
                key,
                "the name is part of a file name: use 1 to 64 letters, digits, `.`, `_` or `-`, not starting with a dot",
            );
            None
        }
    }

    fn region(&mut self, node: &Node) -> Option<Rect> {
        let mut f = self.fields(
            node,
            "screenshot.region",
            "a mapping with x, y, width and height",
        )?;
        let get = |p: &mut Self, f: &mut Fields<'_>, name: &str, min: i64| -> Option<i32> {
            match f.take(name) {
                Some((_, n)) => {
                    let v = p.number(n, &f.key(name))?;
                    if v.fract() != 0.0 || v < min as f64 || v > f64::from(i32::MAX) {
                        p.err(
                            n.loc,
                            &f.key(name),
                            format!("must be a whole number, {min} or more"),
                        );
                        return None;
                    }
                    Some(v as i32)
                }
                None => {
                    p.err(f.loc, &f.key(name), format!("{name} is missing"));
                    None
                }
            }
        };
        // A live desktop can have monitors left of or above the primary one.
        let low = if self.live { -100_000 } else { 0 };
        let (x, y) = (get(self, &mut f, "x", low), get(self, &mut f, "y", low));
        let (w, h) = (
            get(self, &mut f, "width", 1),
            get(self, &mut f, "height", 1),
        );
        let loc = f.loc;
        self.finish(f, "x, y, width, height");
        let region = Rect::new(x?, y?, w?, h?);
        if !self.monitors.is_empty() && !self.monitors.iter().any(|m| m.contains_rect(&region)) {
            self.err(
                loc,
                "screenshot.region",
                "the region is not inside the desktop of the recipe",
            );
            return None;
        }
        Some(region)
    }

    fn record_start(&mut self, node: &Node) -> Option<Action> {
        let mut fps = crate::capture::record::DEFAULT_FPS;
        let mut max_duration = Duration::from_secs(600);
        if !matches!(node.kind, Kind::Null) {
            let mut f = self.fields(node, "record_start", "a mapping with fps and max_duration")?;
            let mut ok = true;
            if let Some((_, n)) = f.take("fps") {
                match self.whole(
                    n,
                    "record_start.fps",
                    1,
                    u64::from(crate::capture::record::MAX_FPS),
                ) {
                    Some(v) => fps = v as u32,
                    None => ok = false,
                }
            }
            if let Some((_, n)) = f.take("max_duration") {
                match self.duration(n, "record_start.max_duration", Duration::from_secs(3600)) {
                    Some(d) if !d.is_zero() => max_duration = d,
                    Some(_) => {
                        self.err(n.loc, "record_start.max_duration", "must be longer than 0");
                        ok = false;
                    }
                    None => ok = false,
                }
            }
            self.finish(f, "fps, max_duration");
            if !ok {
                return None;
            }
        }
        Some(Action::RecordStart { fps, max_duration })
    }

    fn record_stop(&mut self, node: &Node) -> Option<Action> {
        match &node.kind {
            Kind::Null => {}
            Kind::Map(entries) if entries.is_empty() => {}
            _ => {
                self.err(
                    node.loc,
                    "record_stop",
                    "record_stop has no settings; write `record_stop:` and nothing after it",
                );
                return None;
            }
        }
        Some(Action::RecordStop)
    }

    /// The body of wait_for and assert.
    fn wait(&mut self, node: &Node, key: &str, default_timeout: Duration) -> Option<Wait> {
        let mut f = self.fields(node, key, "a mapping with window, element or still")?;
        let mut ok = true;
        let window = f.take("window");
        let element = f.take("element");
        let still = f.take("still");
        let given = [window.is_some(), element.is_some(), still.is_some()]
            .iter()
            .filter(|g| **g)
            .count();
        if given != 1 {
            self.err(f.loc, key, "give one of window, element and still");
            ok = false;
        }
        let gone = match f.take("gone") {
            Some((k, n)) => {
                let g = self.boolean(n, &f.key("gone"));
                ok &= g.is_some();
                if still.is_some() {
                    self.err(k.loc, &f.key("gone"), "gone does not go with still");
                    ok = false;
                }
                g.unwrap_or(false)
            }
            None => false,
        };
        let timeout = match f.take("timeout") {
            Some((_, n)) => {
                let t = self.duration(n, &f.key("timeout"), MAX_WAIT);
                ok &= t.is_some();
                t.unwrap_or(default_timeout)
            }
            None => default_timeout,
        };
        let what = if let Some((_, n)) = window {
            self.window_match(n, &f.key("window")).map(|w| {
                if gone {
                    WaitWhat::WindowGone(w)
                } else {
                    WaitWhat::Window(w)
                }
            })
        } else if let Some((_, n)) = element {
            self.element(n, &f.key("element"), true).and_then(|spec| {
                let condition = match (spec.contains, gone) {
                    (Some(_), true) => {
                        self.err(n.loc, &f.key("element"), "gone does not go with contains");
                        return None;
                    }
                    (Some(contains), false) => Condition::ElementText {
                        target: Target::Query(spec.query),
                        contains,
                    },
                    (None, true) => Condition::ElementGone(Target::Query(spec.query)),
                    (None, false) => Condition::ElementAppears(spec.query),
                };
                Some(WaitWhat::Condition(condition))
            })
        } else if let Some((_, n)) = still {
            self.duration(n, &f.key("still"), MAX_WAIT).map(|quiet| {
                WaitWhat::Condition(Condition::Still {
                    monitor: None,
                    quiet,
                })
            })
        } else {
            None
        };
        self.finish(f, "window, element, still, gone, timeout");
        let what = what?;
        if !ok {
            return None;
        }
        if let WaitWhat::Condition(c) = &what
            && let Err(e) = c.validate(timeout)
        {
            self.err(node.loc, key, invalid_message(&e));
            return None;
        }
        Some(Wait { what, timeout })
    }
}

struct ElementSpec {
    query: Query,
    contains: Option<String>,
}

/// The sentence of an `InvalidArgument` error, without the words around it.
fn invalid_message(e: &Error) -> String {
    match e {
        Error::InvalidArgument(message) => message.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::Scroll;
    use crate::recipe::DEFAULT_ASSERT_TIMEOUT;

    fn no_vars() -> BTreeMap<String, String> {
        BTreeMap::new()
    }

    fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    /// A recipe with the given steps (YAML lines, already indented below `steps:`).
    fn with_steps(steps: &str) -> String {
        format!("version: 1\nname: t\nsteps:\n{steps}")
    }

    fn ok(yaml: &str) -> Recipe {
        match parse(yaml, &no_vars()) {
            Ok(r) => r,
            Err(p) => panic!("{p}\n--- in\n{yaml}"),
        }
    }

    fn ok_step(step: &str) -> Step {
        let r = ok(&with_steps(&format!("  - {step}\n")));
        r.steps.into_iter().next().unwrap()
    }

    fn problems_of(yaml: &str, given: &BTreeMap<String, String>) -> Vec<String> {
        match parse(yaml, given) {
            Ok(r) => panic!("no problem found in {yaml}: {r:#?}"),
            Err(p) => p.iter().map(ToString::to_string).collect(),
        }
    }

    fn problems(yaml: &str) -> Vec<String> {
        problems_of(yaml, &no_vars())
    }

    fn one_step_problem(step: &str) -> String {
        let p = problems(&with_steps(&format!("  - {step}\n")));
        assert_eq!(p.len(), 1, "{p:#?}");
        p.into_iter().next().unwrap()
    }

    const SPEC_EXAMPLE: &str = r#"
version: 1
name: editor-smoke
desktop: { mode: isolated, size: 1280x800 }
vars: { message: "Zdravo, svete" }
every: 500ms                    # gap between step starts
repeat: { times: 3, every: 20s }
record: true
steps:
  - launch: { app_id: org.gnome.TextEditor }
  - wait_for: { window: "Text Editor", timeout: 10s }
  - click: { x: 640, y: 400 }          # 500 ms after the wait finishes
  - type: "${message}"
  - press: ctrl+a
    after: 1s                          # 1 s after the previous step started
  - screenshot: selected
    at: 8s                             # 8 s after this repeat started
  - assert: { element: { role: text, contains: "${message}" } }
"#;

    #[test]
    fn the_example_of_the_spec_is_a_recipe() {
        let r = ok(SPEC_EXAMPLE);
        assert_eq!(r.name, "editor-smoke");
        assert_eq!(r.every, Duration::from_millis(500));
        assert_eq!(r.repeat.times, 3);
        assert_eq!(r.repeat.every, Some(Duration::from_secs(20)));
        assert!(r.record);
        let kinds: Vec<_> = r.steps.iter().map(|s| s.action.name()).collect();
        assert_eq!(
            kinds,
            [
                "launch",
                "wait_for",
                "click",
                "type",
                "press",
                "screenshot",
                "assert"
            ]
        );
        assert_eq!(r.steps[4].timing.after, Some(Duration::from_secs(1)));
        assert_eq!(r.steps[5].timing.at, Some(Duration::from_secs(8)));
        assert!(matches!(&r.steps[3].action, Action::Type { text, .. } if text == "Zdravo, svete"));
        let Action::Assert(wait) = &r.steps[6].action else {
            panic!()
        };
        assert_eq!(wait.timeout, DEFAULT_ASSERT_TIMEOUT);
        assert_eq!(
            wait.what,
            WaitWhat::Condition(Condition::ElementText {
                target: Target::Query(Query {
                    role: Some("text".into()),
                    ..Query::default()
                }),
                contains: "Zdravo, svete".into(),
            })
        );
    }

    #[test]
    fn a_minimal_recipe_has_the_defaults() {
        let r = ok(&with_steps("  - sleep: 1s\n"));
        assert_eq!(r.every, DEFAULT_EVERY);
        assert_eq!(r.repeat, Repeat::default());
        assert!(!r.record);
        assert_eq!(r.desktop, DesktopOptions::default());
    }

    #[test]
    fn the_desktop_section_sets_what_a_desktop_supports() {
        let r = ok(
            "version: 1\nname: t\ndesktop:\n  size: 1024x768\n  scale: 2\n  layouts: [rs+latin, us]\n  env: { LANG: C.UTF-8 }\n  notifications: true\nsteps:\n  - sleep: 1s\n",
        );
        assert_eq!(r.desktop.monitors, [(1024, 768)]);
        assert_eq!(r.desktop.scale, 2.0);
        assert_eq!(r.desktop.keyboard_layouts, ["rs+latin", "us"]);
        assert_eq!(r.desktop.env, [("LANG".to_owned(), "C.UTF-8".to_owned())]);
        assert!(r.desktop.notifications);
    }

    #[test]
    fn live_mode_needs_the_permission_of_the_caller() {
        let p = problems("version: 1\nname: t\ndesktop: { mode: live }\nsteps:\n  - sleep: 1s\n");
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("--allow-live"), "{p:?}");
        assert!(p[0].contains("Only the user can add the flag"), "{p:?}");
        let p = problems("version: 1\nname: t\ndesktop: { mode: other }\nsteps:\n  - sleep: 1s\n");
        assert!(p[0].contains("the modes are isolated and live"), "{p:?}");
    }

    fn live(yaml: &str) -> Result<Recipe, Problems> {
        parse_with(yaml, &no_vars(), &Options { allow_live: true })
    }

    #[test]
    fn live_recipes_are_valid_when_allowed_and_skip_the_geometry_checks() {
        let r = live(
            "version: 1\nname: t\ndesktop: { mode: live }\nsteps:\n  - move: { x: -300, y: 5000 }\n  - screenshot: { region: { x: -1920, y: 0, width: 10, height: 10 } }\n",
        )
        .unwrap_or_else(|p| panic!("{p}"));
        assert!(r.live);
        assert_eq!(r.desktop, DesktopOptions::default());
        // Without the permission the same file is refused, and an isolated one is not live.
        assert!(!ok(&with_steps("  - sleep: 1s\n")).live);
        let r = live("version: 1\nname: t\ndesktop: { mode: isolated }\nsteps:\n  - sleep: 1s\n")
            .unwrap();
        assert!(!r.live);
    }

    #[test]
    fn live_recipes_cannot_set_what_only_a_private_desktop_has() {
        for key in [
            "size: 1280x800",
            "scale: 2",
            "layouts: [us]",
            "env: {A: b}",
            "notifications: true",
        ] {
            let yaml = format!(
                "version: 1\nname: t\ndesktop: {{ mode: live, {key} }}\nsteps:\n  - sleep: 1s\n"
            );
            let e = live(&yaml).unwrap_err().to_string();
            assert!(e.contains("cannot be set in live mode"), "{key}: {e}");
        }
    }

    #[test]
    fn desktop_options_are_checked_like_the_tool_checks_them() {
        for (desktop, expected) in [
            ("{ size: big }", "WIDTHxHEIGHT"),
            ("{ size: 10x10 }", "monitor sizes"),
            ("{ scale: 9 }", "scale must be"),
            ("{ layouts: [] }", "at least one keyboard layout"),
            ("{ env: { WAYLAND_DISPLAY: x } }", "cannot be set"),
        ] {
            let p = problems(&format!(
                "version: 1\nname: t\ndesktop: {desktop}\nsteps:\n  - sleep: 1s\n"
            ));
            assert!(p[0].contains(expected), "{desktop}: {p:?}");
        }
    }

    #[test]
    fn every_action_has_a_form() {
        let cases: &[(&str, &str)] = &[
            ("launch: { app_id: org.gnome.TextEditor }", "launch"),
            (
                "launch: { command: [gnome-calculator, --x], cwd: /tmp, env: { A: b } }",
                "launch",
            ),
            ("activate: Text Editor", "activate"),
            ("activate: { app_id: org.gnome.TextEditor }", "activate"),
            ("move: { x: 10, y: 20 }", "move"),
            (
                "move: { element: { role: button, name: Save }, duration: 1s }",
                "move",
            ),
            ("click: { x: 10, y: 20 }", "click"),
            (
                "click: { x: 10.5, y: 20, button: right, count: 2, modifiers: [ctrl, shift] }",
                "click",
            ),
            ("click: { element: { role: button, name: Save } }", "click"),
            (
                "drag: { from: { x: 1, y: 2 }, to: { element: { role: label, name: drop } }, duration: 2s }",
                "drag",
            ),
            ("scroll: { dy: 3 }", "scroll"),
            (
                "scroll: { x: 100, y: 100, dx: 1, dy: -2.5, unit: pixels }",
                "scroll",
            ),
            ("scroll: { element: { role: list item }, dy: 3 }", "scroll"),
            ("type: hello", "type"),
            (
                "type: { text: hello, method: paste, terminal: true }",
                "type",
            ),
            ("press: ctrl+shift+s", "press"),
            ("screenshot:", "screenshot"),
            ("screenshot: after", "screenshot"),
            (
                "screenshot: { name: a, window: Editor, full: true, settle: false }",
                "screenshot",
            ),
            (
                "screenshot: { region: { x: 0, y: 0, width: 100, height: 50 } }",
                "screenshot",
            ),
            ("record_start:", "record_start"),
            (
                "record_start: { fps: 10, max_duration: 2m }",
                "record_start",
            ),
            ("wait_for: { window: Editor }", "wait_for"),
            (
                "wait_for: { window: { title: Ed, app_id: org.x } , gone: true }",
                "wait_for",
            ),
            (
                "wait_for: { element: { role: button, name: Save }, timeout: 1s }",
                "wait_for",
            ),
            (
                "wait_for: { element: { role: button, name: Save }, gone: true }",
                "wait_for",
            ),
            ("wait_for: { still: 300ms }", "wait_for"),
            ("assert: { element: { role: text, text: hi } }", "assert"),
            ("sleep: 1.5s", "sleep"),
        ];
        for (step, kind) in cases {
            // A recording needs a stop; the rest need nothing.
            let yaml = if *kind == "record_start" {
                format!("  - {step}\n  - record_stop:\n")
            } else {
                format!("  - {step}\n")
            };
            let r = ok(&with_steps(&yaml));
            assert_eq!(r.steps[0].action.name(), *kind, "{step}");
        }
        ok(&with_steps("  - record_start:\n  - record_stop:\n"));
        ok(&with_steps("  - record_start:\n  - record_stop: {}\n"));
    }

    #[test]
    fn a_click_by_point_and_by_element_both_work_and_so_do_the_others() {
        let Action::Click {
            spot,
            button,
            count,
            modifiers,
        } = ok_step("click: { x: 640, y: 400.5, button: middle, count: 3, modifiers: [alt] }")
            .action
        else {
            panic!()
        };
        assert_eq!(
            spot,
            Spot::Point {
                x: 640.0,
                y: 400.5,
                shot_id: None
            }
        );
        assert_eq!(
            (button, count, modifiers),
            (Button::Middle, 3, vec![Modifier::Alt])
        );

        let Action::Click { spot, .. } =
            ok_step("click: { element: { role: button, name: Save } }").action
        else {
            panic!()
        };
        assert_eq!(
            spot,
            Spot::Element(Target::Query(Query {
                role: Some("button".into()),
                name: Some("Save".into()),
                ..Query::default()
            }))
        );
        let Action::Drag {
            from,
            to,
            button,
            duration,
        } = ok_step("drag: { from: { x: 1, y: 2 }, to: { element: { role: label } } }").action
        else {
            panic!()
        };
        assert!(matches!(from, Spot::Point { .. }) && matches!(to, Spot::Element(_)));
        assert_eq!(
            (button, duration),
            (Button::Left, Duration::from_millis(500))
        );
        let Action::Scroll { spot, amount } = ok_step("scroll: { dy: 3 }").action else {
            panic!()
        };
        assert_eq!((spot, amount), (None, Scroll::Steps { dx: 0, dy: 3 }));
    }

    #[test]
    fn timing_keys_and_flags_are_read() {
        let s = ok_step(
            "press: a\n    after: 250ms\n    on_late: skip\n    continue_on_error: true\n    name: tap",
        );
        assert_eq!(
            s.timing,
            Timing {
                after: Some(Duration::from_millis(250)),
                at: None
            }
        );
        assert_eq!(s.on_late, OnLate::Skip);
        assert!(s.continue_on_error);
        assert_eq!(s.name.as_deref(), Some("tap"));
        assert_eq!(s.number, 1);
    }

    // ---- problems ----

    #[test]
    fn unknown_keys_are_refused_everywhere_and_the_allowed_ones_are_listed() {
        for (yaml, key) in [
            (
                "version: 1\nname: t\nsteps:\n  - sleep: 1s\nextra: 1\n",
                "extra",
            ),
            (
                "version: 1\nname: t\ndesktop: { sise: 1x1 }\nsteps:\n  - sleep: 1s\n",
                "desktop.sise",
            ),
            (
                "version: 1\nname: t\nrepeat: { times: 1, evry: 1s }\nsteps:\n  - sleep: 1s\n",
                "repeat.evry",
            ),
            (
                "version: 1\nname: t\nsteps:\n  - sleep: 1s\n    aftr: 1s\n",
                "aftr",
            ),
            (
                "version: 1\nname: t\nsteps:\n  - click: { x: 1, y: 1, bttn: left }\n",
                "click.bttn",
            ),
            (
                "version: 1\nname: t\nsteps:\n  - click: { element: { role: button, nme: x } }\n",
                "click.element.nme",
            ),
            (
                "version: 1\nname: t\nsteps:\n  - launch: { app_id: x, wd: / }\n",
                "launch.wd",
            ),
            (
                "version: 1\nname: t\nsteps:\n  - wait_for: { window: x, timout: 1s }\n",
                "wait_for.timout",
            ),
            (
                "version: 1\nname: t\nsteps:\n  - drag: { from: { x: 1, y: 1, z: 2 }, to: { x: 1, y: 1 } }\n",
                "drag.from.z",
            ),
            (
                "version: 1\nname: t\nsteps:\n  - screenshot: { name: a, region: { x: 0, y: 0, width: 1, height: 1, d: 1 } }\n",
                "screenshot.region.d",
            ),
        ] {
            let p = problems(yaml);
            assert_eq!(p.len(), 1, "{yaml}: {p:#?}");
            assert!(
                p[0].contains(&format!(
                    "unknown key `{}`",
                    key.rsplit('.').next().unwrap()
                )),
                "{p:?}"
            );
            assert!(p[0].contains(key), "{key}: {p:?}");
            assert!(p[0].contains("line "), "{key}: {p:?}");
        }
    }

    #[test]
    fn a_problem_names_the_step_the_key_and_the_line_and_column() {
        let p = problems(
            "version: 1\nname: t\nsteps:\n  - sleep: 1s\n  - click: { x: 1, y: 2, button: left }\n    pause: 3\n",
        );
        assert_eq!(p.len(), 1);
        assert!(
            p[0].starts_with("step 2, pause (line 6, column 5): unknown key `pause`"),
            "{p:?}"
        );
        let p = problems("version: 1\nname: t\nsteps:\n  - click: { x: 5000, y: 2 }\n");
        assert!(
            p[0].starts_with("step 1, click.x (line 4, column 17): "),
            "{p:?}"
        );
    }

    #[test]
    fn all_problems_come_back_at_once() {
        let yaml = r#"
version: 1
name: t
desktop: { size: 800x600 }
every: soon
steps:
  - click: { x: 900, y: 10 }
  - type: ${missing}
  - press: ctrl+nope
  - sleep: 1s
    after: 1s
    at: 2s
  - frobnicate: 1
  - click: { x: 1, y: 1, count: 9 }
"#;
        let p = problems(yaml);
        assert_eq!(p.len(), 7, "{p:#?}");
        assert!(
            p[0].contains("every") && p[0].contains("not a duration"),
            "{p:#?}"
        );
        assert!(p[1].starts_with("step 1, click.x"), "{p:#?}");
        assert!(p[2].starts_with("step 2, type"), "{p:#?}");
        assert!(p[3].starts_with("step 3, press"), "{p:#?}");
        assert!(
            p[4].starts_with("step 4, at") && p[4].contains("not both"),
            "{p:#?}"
        );
        assert!(p[5].starts_with("step 5"), "{p:#?}");
        assert!(p[6].starts_with("step 6, click.count"), "{p:#?}");
    }

    #[test]
    fn a_syntax_error_is_the_only_problem_and_has_a_position() {
        let p = problems("version: 1\nname: [t\n");
        assert_eq!(p.len(), 1);
        assert!(p[0].contains("line "), "{p:?}");
    }

    #[test]
    fn top_level_keys_are_required_and_checked() {
        let p = problems("name: t\nsteps:\n  - sleep: 1s\n");
        assert!(p[0].contains("version is missing"), "{p:?}");
        let p = problems("version: 2\nname: t\nsteps:\n  - sleep: 1s\n");
        assert!(p[0].contains("only version 1 exists"), "{p:?}");
        let p = problems("version: 1\nsteps:\n  - sleep: 1s\n");
        assert!(p[0].contains("name is missing"), "{p:?}");
        let p = problems("version: 1\nname: t\n");
        assert!(p[0].contains("steps is missing"), "{p:?}");
        let p = problems("version: 1\nname: t\nsteps: []\n");
        assert!(p[0].contains("no steps"), "{p:?}");
        let p = problems("- a\n- b\n");
        assert!(p[0].contains("expected a mapping"), "{p:?}");
        let p = problems("version: 1\nname: t\nsteps: 3\n");
        assert!(p[0].contains("expected a list of steps"), "{p:?}");
    }

    #[test]
    fn a_step_has_exactly_one_action() {
        let p = one_step_problem("after: 1s");
        assert!(p.contains("has no action"), "{p}");
        let p = one_step_problem("press: a\n    sleep: 1s");
        assert!(p.contains("more than one action (press and sleep)"), "{p}");
        let p = problems("version: 1\nname: t\nsteps:\n  - 5\n");
        assert!(p[0].contains("expected a mapping with one action"), "{p:?}");
    }

    #[test]
    fn names_are_safe_as_folder_names() {
        for good in ["a", "editor-smoke", "A_1.2", &"x".repeat(64)] {
            ok(&format!(
                "version: 1\nname: {good}\nsteps:\n  - sleep: 1s\n"
            ));
        }
        for bad in [
            "\"../x\"",
            "\"a b\"",
            ".hidden",
            "\"a/b\"",
            "\"\"",
            &format!("\"{}\"", "x".repeat(65)),
            "\"é\"",
        ] {
            let p = problems(&format!("version: 1\nname: {bad}\nsteps:\n  - sleep: 1s\n"));
            assert!(p[0].contains("folder name"), "{bad}: {p:?}");
        }
    }

    #[test]
    fn points_outside_the_desktop_of_the_recipe_are_refused() {
        // 800x600 at scale 2 is 400x300 logical pixels.
        let desktop = "desktop: { size: 800x600, scale: 2 }\n";
        let step = |s: &str| format!("version: 1\nname: t\n{desktop}steps:\n  - {s}\n");
        ok(&step("click: { x: 399, y: 299 }"));
        for bad in [
            "click: { x: 400, y: 0 }",
            "click: { x: 0, y: 300 }",
            "click: { x: -1, y: 0 }",
            "move: { x: 1000, y: 1 }",
            "drag: { from: { x: 1, y: 1 }, to: { x: 1, y: 301 } }",
            "scroll: { x: 500, y: 1, dy: 1 }",
        ] {
            let p = problems(&step(bad));
            assert_eq!(p.len(), 1, "{bad}: {p:?}");
            assert!(p[0].contains("outside the desktop"), "{bad}: {p:?}");
        }
        let p = problems(&step(
            "screenshot: { region: { x: 300, y: 0, width: 200, height: 10 } }",
        ));
        assert!(p[0].contains("not inside the desktop"), "{p:?}");
        // The default desktop is 1280x800.
        ok(&with_steps("  - click: { x: 1279, y: 799 }\n"));
        assert_eq!(
            problems(&with_steps("  - click: { x: 1280, y: 799 }\n")).len(),
            1
        );
    }

    #[test]
    fn a_point_needs_both_coordinates_or_an_element() {
        assert!(one_step_problem("click: { x: 1 }").contains("give both x and y"));
        assert!(one_step_problem("click: { y: 1 }").contains("give both x and y"));
        assert!(one_step_problem("click: {}").contains("give x and y, or an element"));
        assert!(
            one_step_problem("click: { x: 1, y: 1, element: { role: button } }")
                .contains("not both")
        );
        assert!(one_step_problem("scroll: { x: 1, dy: 1 }").contains("give both"));
        // Scroll may have no place at all.
        ok_step("scroll: { dx: 1 }");
    }

    #[test]
    fn counts_and_amounts_are_checked() {
        assert!(one_step_problem("click: { x: 1, y: 1, count: 0 }").contains("from 1 to 3"));
        assert!(one_step_problem("click: { x: 1, y: 1, count: 4 }").contains("from 1 to 3"));
        assert!(one_step_problem("click: { x: 1, y: 1, count: 1.5 }").contains("whole number"));
        assert!(one_step_problem("scroll: { dy: 0 }").contains("nothing to scroll"));
        assert!(one_step_problem("scroll: { dy: 1.5 }").contains("whole wheel clicks"));
        assert!(one_step_problem("scroll: { dy: 100000 }").contains("between"));
        assert!(
            one_step_problem("drag: { from: { x: 1, y: 1 }, to: { x: 2, y: 2 }, duration: 31s }")
                .contains("limit of 30s")
        );
        assert!(one_step_problem("sleep: 2h").contains("limit of 1h"));
        assert!(one_step_problem("record_start: { fps: 0 }").contains("from 1 to 60"));
        assert!(one_step_problem("record_start: { fps: 61 }").contains("from 1 to 60"));
        assert!(one_step_problem("wait_for: { window: x, timeout: 26s }").contains("limit of 25s"));
        assert!(
            one_step_problem("click: { x: 1, y: 1, button: fourth }")
                .contains("left, right or middle")
        );
        assert!(
            one_step_problem("click: { x: 1, y: 1, modifiers: [hyper] }").contains("modifiers are")
        );
        assert!(one_step_problem("scroll: { dy: 1, unit: lines }").contains("steps or pixels"));
        assert!(
            one_step_problem("type: { text: a, method: telepathy }")
                .contains("auto, keys or paste")
        );
    }

    #[test]
    fn repeat_and_run_limits_are_checked() {
        let with = |repeat: &str, steps: usize| {
            let steps: String = (0..steps).map(|_| "  - sleep: 1ms\n").collect();
            format!("version: 1\nname: t\nrepeat: {repeat}\nsteps:\n{steps}")
        };
        ok(&with("{ times: 1000, every: 1s }", 1));
        ok(&with("{ times: 1 }", 1));
        for (repeat, expected) in [
            ("{ times: 0 }", "from 1 to 1000"),
            ("{ times: 1001, every: 1s }", "from 1 to 1000"),
            ("{ times: 2 }", "every is missing"),
            ("{ every: 1s }", "times is missing"),
            ("{ times: 1.5, every: 1s }", "whole number"),
        ] {
            let p = problems(&with(repeat, 1));
            assert!(p[0].contains(expected), "{repeat}: {p:?}");
        }
        let p = problems(&with("{ times: 1000, every: 1s }", 11));
        assert!(
            p[0].contains("11000 steps") && p[0].contains("10000"),
            "{p:?}"
        );
        let p = problems(&with("{ times: 1 }", 501));
        assert!(p[0].contains("at most 500 steps"), "{p:?}");
        ok(&with("{ times: 2, every: 40m }", 1));
        let p = problems(&with("{ times: 3, every: 40m }", 1));
        assert!(p[0].contains("the run takes at least 4800"), "{p:?}");
    }

    #[test]
    fn times_that_cannot_work_are_refused() {
        let p = problems(&with_steps(
            "  - press: a\n    at: 8s\n  - press: b\n    at: 5s\n",
        ));
        assert!(
            p[0].starts_with("step 2, at") && p[0].contains("before step 1"),
            "{p:?}"
        );
        let p = problems(&with_steps("  - sleep: 5s\n  - press: b\n    at: 2s\n"));
        assert!(p[0].contains("before step 1 ends"), "{p:?}");
        ok(&with_steps(
            "  - launch: { app_id: x }\n  - press: b\n    at: 8s\n",
        ));
    }

    #[test]
    fn recordings_must_pair_up() {
        let p = problems(&with_steps("  - record_stop:\n"));
        assert!(p[0].contains("no record_start before"), "{p:?}");
        let p = problems(&with_steps("  - record_start:\n  - record_start:\n"));
        assert!(p[0].contains("step 1 is still running"), "{p:?}");
        let p = problems("version: 1\nname: t\nrecord: true\nsteps:\n  - record_start:\n");
        assert!(p[0].contains("record: true"), "{p:?}");
        let p = problems(
            "version: 1\nname: t\nrepeat: { times: 2, every: 1m }\nsteps:\n  - record_start:\n",
        );
        assert!(p[0].contains("never stopped"), "{p:?}");
    }

    #[test]
    fn keys_and_chords_are_checked_without_a_desktop() {
        for good in [
            "a",
            "Return",
            "F5",
            "ctrl+shift+s",
            "alt+Tab",
            "ctrl++",
            "super",
        ] {
            ok_step(&format!("press: \"{good}\""));
        }
        for bad in ["\"\"", "ctrl+", "hyper+a", "nokeyatall", "ctrl+ctrl+a"] {
            let p = one_step_problem(&format!("press: {bad}"));
            assert!(p.contains("not a key or chord"), "{bad}: {p}");
        }
    }

    #[test]
    fn element_queries_are_checked_like_the_tools_check_them() {
        assert!(
            one_step_problem("click: { element: {} }")
                .contains("at least one of role, name and text")
        );
        assert!(one_step_problem("click: { element: { role: wibble } }").contains("is not a role"));
        assert!(
            one_step_problem("click: { element: { name: \"\" } }").contains("name filter is empty")
        );
        assert!(
            one_step_problem("click: { element: { window_id: 3, role: button } }")
                .contains("ids are not known")
        );
        assert!(one_step_problem("click: { element: { id: x } }").contains("ids are not known"));
        assert!(
            one_step_problem("click: { element: { role: button, contains: x } }")
                .contains("only for wait_for and assert")
        );
        assert!(
            one_step_problem("assert: { element: { role: text, text: a, contains: b } }")
                .contains("not both")
        );
        assert!(
            one_step_problem("assert: { element: { contains: b } }")
                .contains("needs a role or a name")
        );
        assert!(
            one_step_problem("assert: { element: { role: text, contains: b }, gone: true }")
                .contains("gone does not go with contains")
        );
        assert!(one_step_problem("click: { element: [a] }").contains("expected a mapping"));
    }

    #[test]
    fn waits_need_exactly_one_thing_to_wait_for() {
        assert!(one_step_problem("wait_for: {}").contains("give one of window, element and still"));
        assert!(one_step_problem("wait_for: { window: a, still: 1s }").contains("give one of"));
        assert!(
            one_step_problem("wait_for: { still: 1s, gone: true }")
                .contains("gone does not go with still")
        );
        assert!(
            one_step_problem("wait_for: { still: 20s, timeout: 10s }")
                .contains("could never match")
        );
        assert!(one_step_problem("wait_for: { window: \"\" }").contains("empty"));
        let Action::WaitFor(w) = ok_step("wait_for: { window: x }").action else {
            panic!()
        };
        assert_eq!(w.timeout, DEFAULT_WAIT_TIMEOUT);
        let Action::WaitFor(w) = ok_step("wait_for: { window: x, gone: true }").action else {
            panic!()
        };
        assert!(matches!(w.what, WaitWhat::WindowGone(_)));
    }

    #[test]
    fn launch_needs_an_app_id_or_a_command() {
        assert!(one_step_problem("launch: {}").contains("give app_id or command"));
        assert!(one_step_problem("launch: { app_id: a, command: [b] }").contains("not both"));
        assert!(one_step_problem("launch: { command: [] }").contains("needs a program"));
        assert!(one_step_problem("launch: { command: [x], cwd: relative }").contains("absolute"));
        assert!(
            one_step_problem("launch: { command: [x], env: { HOME: /x } }")
                .contains("cannot be set")
        );
    }

    #[test]
    fn text_to_type_is_not_empty_and_not_huge() {
        assert!(one_step_problem("type: \"\"").contains("empty"));
        let long = "x".repeat(MAX_TEXT + 1);
        assert!(one_step_problem(&format!("type: {long}")).contains("more than 10000"));
        ok_step(&format!("type: {}", "x".repeat(MAX_TEXT)));
        // A number in YAML is not text; the message says what to do.
        assert!(one_step_problem("type: 1234").contains("put it in quotes"));
    }

    #[test]
    fn durations_need_a_unit() {
        assert!(one_step_problem("sleep: 5").contains("needs a unit"));
        assert!(one_step_problem("sleep: \"5\"").contains("no unit"));
        assert!(one_step_problem("press: a\n    after: soon").contains("not a duration"));
    }

    #[test]
    fn screenshot_names_are_safe_file_names_without_variables() {
        assert!(one_step_problem("screenshot: ../x").contains("part of a file name"));
        assert!(one_step_problem("screenshot: { name: a/b }").contains("part of a file name"));
        let p = problems(
            &with_steps("  - screenshot: \"s-${x}\"\n").replace("steps", "vars: { x: y }\nsteps"),
        );
        assert!(p[0].contains("a label takes no variables"), "{p:?}");
        assert!(
            one_step_problem(
                "screenshot: { window: a, region: { x: 0, y: 0, width: 1, height: 1 } }"
            )
            .contains("not both")
        );
    }

    // ---- variables ----

    #[test]
    fn variables_come_from_the_file_and_the_caller_wins() {
        let yaml = "version: 1\nname: t\nvars: { who: file, n: 3, flag: true }\nsteps:\n  - type: \"hi ${who} ${n} ${flag}\"\n";
        let r = ok(yaml);
        assert!(
            matches!(&r.steps[0].action, Action::Type { text, .. } if text == "hi file 3 true")
        );
        let r = parse(yaml, &vars(&[("who", "caller")])).unwrap();
        assert!(
            matches!(&r.steps[0].action, Action::Type { text, .. } if text == "hi caller 3 true")
        );
    }

    #[test]
    fn a_missing_variable_is_a_problem_with_a_position() {
        let p = problems(&with_steps("  - type: \"a ${nope}\"\n"));
        assert_eq!(p.len(), 1);
        assert!(
            p[0].starts_with("step 1, type (line 4, column 11): the variable nope has no value"),
            "{p:?}"
        );
    }

    #[test]
    fn a_variable_that_the_file_does_not_declare_is_a_problem() {
        let p = problems_of(&with_steps("  - sleep: 1s\n"), &vars(&[("extra", "1")]));
        assert_eq!(p.len(), 1);
        assert!(
            p[0].contains("variable extra was given, but the file does not declare it"),
            "{p:?}"
        );
        let p = problems_of(
            "version: 1\nname: t\nvars: { a: 1 }\nsteps:\n  - sleep: 1s\n",
            &vars(&[("a", "2"), ("b", "3")]),
        );
        assert_eq!(p.len(), 1, "{p:?}");
    }

    #[test]
    fn a_variable_without_a_value_must_be_given() {
        let yaml = "version: 1\nname: t\nvars: { who: }\nsteps:\n  - type: \"${who}\"\n";
        let p = problems(yaml);
        assert!(
            p[0].contains("has no value; give it with --var who=VALUE"),
            "{p:?}"
        );
        let r = parse(yaml, &vars(&[("who", "me")])).unwrap();
        assert!(matches!(&r.steps[0].action, Action::Type { text, .. } if text == "me"));
    }

    #[test]
    fn a_value_with_yaml_syntax_or_a_reference_cannot_change_the_recipe() {
        let evil = [
            "x\n  - press: Return",
            "} ] - press: Return",
            "${other}",
            "a: b\nsteps: []",
            "*anchor",
            "!!python/object x",
            "\"; rm -rf /",
        ];
        for value in evil {
            let r = parse(
                "version: 1\nname: t\nvars: { v: ok, other: no }\nsteps:\n  - type: \"${v}\"\n  - press: a\n",
                &vars(&[("v", value)]),
            )
            .unwrap();
            assert_eq!(r.steps.len(), 2, "{value:?}");
            assert!(matches!(&r.steps[0].action, Action::Type { text, .. } if text == value));
            assert!(matches!(&r.steps[1].action, Action::Press(k) if k == "a"));
        }
    }

    #[test]
    fn a_dollar_dollar_brace_is_a_literal() {
        let yaml = "version: 1\nname: t\nvars: { x: 1 }\nsteps:\n  - type: \"price $${5} and $${x} but ${x}\"\n";
        let r = ok(yaml);
        assert!(
            matches!(&r.steps[0].action, Action::Type { text, .. } if text == "price ${5} and ${x} but 1")
        );
    }

    #[test]
    fn variables_can_fill_numbers_and_durations_but_never_keys() {
        let yaml = "version: 1\nname: t\nvars: { px: \"640\", gap: 2s, count: \"2\" }\nsteps:\n  - click: { x: \"${px}\", y: 10, count: \"${count}\" }\n    after: \"${gap}\"\n";
        let r = ok(yaml);
        let Action::Click { spot, count, .. } = &r.steps[0].action else {
            panic!()
        };
        assert_eq!(
            *spot,
            Spot::Point {
                x: 640.0,
                y: 10.0,
                shot_id: None
            }
        );
        assert_eq!(*count, 2);
        assert_eq!(r.steps[0].timing.after, Some(Duration::from_secs(2)));
        // A variable in a key is not replaced, so it is an unknown key.
        let p =
            problems("version: 1\nname: t\nvars: { k: click }\nsteps:\n  - ${k}: { x: 1, y: 1 }\n");
        assert!(
            p.iter()
                .any(|m| m.contains("has no action") || m.contains("unknown key")),
            "{p:?}"
        );
        // A bad number from a variable is a problem at its place.
        let p = problems_of(
            "version: 1\nname: t\nvars: { px: a }\nsteps:\n  - click: { x: \"${px}\", y: 1 }\n",
            &no_vars(),
        );
        assert!(p[0].contains("expected a number"), "{p:?}");
    }

    #[test]
    fn variables_in_the_file_values_are_not_expanded_inside_each_other() {
        let r =
            ok("version: 1\nname: t\nvars: { a: \"${b}\", b: x }\nsteps:\n  - type: \"${a}\"\n");
        assert!(matches!(&r.steps[0].action, Action::Type { text, .. } if text == "${b}"));
    }

    #[test]
    fn labels_take_no_variables() {
        let p = problems("version: 1\nname: \"t-${x}\"\nvars: { x: y }\nsteps:\n  - sleep: 1s\n");
        assert!(p[0].contains("a label takes no variables"), "{p:?}");
        let p = problems(
            "version: 1\nname: t\nvars: { x: y }\nsteps:\n  - sleep: 1s\n    name: \"a ${x}\"\n",
        );
        assert!(p[0].contains("a label takes no variables"), "{p:?}");
    }

    #[test]
    fn secrets_are_the_variable_values_and_the_typed_texts() {
        let r = ok(
            "version: 1\nname: t\nvars: { pw: hunter2 }\nsteps:\n  - type: \"${pw}\"\n  - type: literal text\n  - press: a\n",
        );
        assert!(r.secrets.contains(&"hunter2".to_owned()));
        assert!(r.secrets.contains(&"literal text".to_owned()));
        assert!(!r.secrets.contains(&"a".to_owned()));
    }

    #[test]
    fn variable_names_follow_the_identifier_rules() {
        let p = problems("version: 1\nname: t\nvars: { a-b: 1 }\nsteps:\n  - sleep: 1s\n");
        assert!(p[0].contains("letters, digits and _"), "{p:?}");
        let p = problems("version: 1\nname: t\nvars: { a: 1.5 }\nsteps:\n  - sleep: 1s\n");
        assert!(p[0].contains("put it in quotes"), "{p:?}");
        let p = problems("version: 1\nname: t\nvars: [a]\nsteps:\n  - sleep: 1s\n");
        assert!(p[0].contains("expected a mapping"), "{p:?}");
    }

    #[test]
    fn the_planned_schedule_follows_from_a_parsed_recipe() {
        let r = ok(SPEC_EXAMPLE);
        let facts: Vec<_> = r.steps.iter().map(Step::facts).collect();
        let plan = super::super::timing::schedule(&facts, r.every);
        assert_eq!(plan.len(), 7);
        assert_eq!(plan[5].earliest_start, Duration::from_secs(8));
    }
}
