//! `gnome-desktop-mcp run` and `validate`: the same recipes without an MCP client.
//!
//! Progress goes to stderr and the result to stdout, so that a script can read the result.
//! Exit codes: 0 passed, 1 the recipe failed or the run broke, 2 the recipe is invalid or
//! the usage is wrong, 130 and 143 after a clean cancel by SIGINT and SIGTERM.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use tokio::signal::unix::{SignalKind, signal};

use super::manager::{Runs, StartRequest};
use super::plan::{InvalidOut, ValidOut, plan};
use super::result::{RepeatRecord, RunStatus, StepRecord, StepStatus};
use super::runner::Observer;
use super::schema::Recipe;
use super::{Problems, vars};
use crate::desktop::{LivePolicy, Registry};
use crate::error::Error;

pub const EXIT_PASSED: u8 = 0;
pub const EXIT_FAILED: u8 = 1;
pub const EXIT_INVALID: u8 = 2;
pub const EXIT_SIGINT: u8 = 130;
pub const EXIT_SIGTERM: u8 = 143;

pub struct ValidateOptions {
    pub file: PathBuf,
    pub vars: Vec<String>,
    pub json: bool,
    /// Accept `mode: live`, as `run --allow-live` does.
    pub allow_live: bool,
}

pub struct RunOptions {
    pub file: PathBuf,
    pub vars: Vec<String>,
    pub out: Option<PathBuf>,
    pub json: bool,
    /// The recipe may act on the real desktop of the user. Only the user adds this flag.
    pub allow_live: bool,
}

/// `name=value` pairs of `--var`. A name given twice is a mistake, not an override.
pub fn parse_vars(pairs: &[String]) -> Result<BTreeMap<String, String>, String> {
    let mut map = BTreeMap::new();
    for pair in pairs {
        let Some((name, value)) = pair.split_once('=') else {
            return Err(format!("--var {pair:?} is not NAME=VALUE"));
        };
        if !vars::is_name(name) {
            return Err(format!("{name:?} is not a valid variable name"));
        }
        if map.insert(name.to_owned(), value.to_owned()).is_some() {
            return Err(format!("--var {name} is given more than once"));
        }
    }
    Ok(map)
}

/// Reads and checks a recipe. On failure returns what to print, already with the exit code.
fn load(
    file: &std::path::Path,
    var_args: &[String],
    json: bool,
    allow_live: bool,
) -> Result<Recipe, ExitCode> {
    let usage = |message: String| {
        eprintln!("gnome-desktop-mcp: {message}");
        ExitCode::from(EXIT_INVALID)
    };
    let given = parse_vars(var_args).map_err(usage)?;
    let text = super::read_file(file).map_err(|e| usage(e.to_string()))?;
    super::parse_with(&text, &given, &super::ParseOptions { allow_live }).map_err(|problems| {
        print_problems(&problems, json);
        ExitCode::from(EXIT_INVALID)
    })
}

fn print_problems(problems: &Problems, json: bool) {
    if json {
        let out = InvalidOut {
            valid: false,
            problems: problems.0.clone(),
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&out).expect("serialises")
        );
    } else {
        eprintln!("The recipe is not valid. {problems}");
    }
}

fn describe(valid: &ValidOut) -> String {
    let mut out = format!(
        "recipe {:?} is valid\n{} steps, {} repeat(s)\n",
        valid.name, valid.steps, valid.repeats
    );
    if let Some(every) = valid.repeat_every_ms {
        out.push_str(&format!("a repeat starts every {every} ms\n"));
    }
    out.push_str("planned schedule of one repeat:\n");
    for step in &valid.schedule {
        let when = match (step.at_ms, step.after_end_of, step.plus_ms) {
            (Some(at), _, _) => format!("at {at} ms"),
            (None, Some(of), Some(plus)) => format!("{plus} ms after the end of step {of}"),
            _ => String::new(),
        };
        let name = step
            .name
            .as_deref()
            .map(|n| format!(" ({n})"))
            .unwrap_or_default();
        out.push_str(&format!(
            "  step {:>3}  {:<12} {when}{name}\n",
            step.step, step.action
        ));
    }
    out
}

pub fn validate(options: ValidateOptions) -> ExitCode {
    let recipe = match load(
        &options.file,
        &options.vars,
        options.json,
        options.allow_live,
    ) {
        Ok(recipe) => recipe,
        Err(code) => return code,
    };
    let valid = plan(&recipe);
    if options.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&valid).expect("serialises")
        );
    } else {
        print!("{}", describe(&valid));
    }
    ExitCode::from(EXIT_PASSED)
}

/// Prints one line per step, to stderr. Never the text of a step: messages are cleaned.
struct Progress {
    repeats: u32,
}

impl Observer for Progress {
    fn repeat_started(&self, record: &RepeatRecord) {
        if self.repeats > 1 {
            eprintln!(
                "repeat {}/{} started at {} ms",
                record.repeat, self.repeats, record.started_ms
            );
        }
    }

    fn step_started(&self, step: usize, repeat: u32, action: &'static str) {
        let repeat = if self.repeats > 1 {
            format!("[{repeat}/{}] ", self.repeats)
        } else {
            String::new()
        };
        eprintln!("{repeat}step {step} {action}: started");
    }

    fn step_finished(&self, record: &StepRecord) {
        let status = match record.status {
            StepStatus::Passed => "passed",
            StepStatus::Failed if record.continued => "failed (ignored)",
            StepStatus::Failed => "FAILED",
            StepStatus::Skipped => "skipped (late)",
            StepStatus::Cancelled => "cancelled",
        };
        let repeat = if self.repeats > 1 {
            format!("[{}/{}] ", record.repeat, self.repeats)
        } else {
            String::new()
        };
        let mut line = format!(
            "{repeat}step {} {}: {status}, planned {} ms, late {} ms",
            record.step, record.action, record.planned_ms, record.late_ms
        );
        if let Some(error) = &record.error {
            line.push_str(&format!(" [{}] {}", error.code, error.message));
        }
        eprintln!("{line}");
    }
}

pub fn run(options: RunOptions) -> ExitCode {
    let recipe = match load(
        &options.file,
        &options.vars,
        options.json,
        options.allow_live,
    ) {
        Ok(recipe) => recipe,
        Err(code) => return code,
    };
    crate::mcp::init_logging();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("gnome-desktop-mcp: cannot start the runtime: {e}");
            return ExitCode::from(EXIT_FAILED);
        }
    };
    let code = runtime.block_on(play(recipe, options));
    // Everything is closed; a stuck background read must not keep the process alive.
    runtime.shutdown_timeout(Duration::from_secs(2));
    ExitCode::from(code)
}

async fn play(recipe: Recipe, options: RunOptions) -> u8 {
    // Before anything starts: a signal while the desktop opens must still clean up.
    let (mut int, mut term) = match (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) {
        (Ok(int), Ok(term)) => (int, term),
        (Err(e), _) | (_, Err(e)) => {
            eprintln!("gnome-desktop-mcp: cannot listen for signals: {e}");
            return EXIT_FAILED;
        }
    };
    let policy = if options.allow_live {
        LivePolicy::FromEnvironment
    } else {
        LivePolicy::Forbidden
    };
    let registry = Arc::new(Registry::new().with_live(policy));
    let runs = Runs::new(registry.clone());
    let observer: Arc<dyn Observer> = Arc::new(Progress {
        repeats: recipe.repeat.times,
    });
    let started = runs.start(StartRequest {
        recipe,
        desktop_id: None,
        out: options.out.clone(),
        observer: Some(observer),
    });
    let run = match started {
        Ok(run) => run,
        Err(e) => {
            eprintln!("gnome-desktop-mcp: {e}");
            return match e {
                Error::InvalidArgument(_) => EXIT_INVALID,
                _ => EXIT_FAILED,
            };
        }
    };
    eprintln!("run {} writes to {}", run.id, run.dir.display());

    let mut by_signal = None;
    loop {
        tokio::select! {
            finished = run.wait_finished(Duration::from_secs(3600)) => {
                if finished { break; }
            }
            _ = int.recv(), if by_signal.is_none() => {
                eprintln!("Ctrl+C: stopping the recipe");
                by_signal = Some(EXIT_SIGINT);
                run.cancel_token().cancel();
            }
            _ = term.recv(), if by_signal.is_none() => {
                eprintln!("SIGTERM: stopping the recipe");
                by_signal = Some(EXIT_SIGTERM);
                run.cancel_token().cancel();
            }
        }
    }
    registry.close_all().await;

    let snapshot = run.snapshot();
    if options.json {
        match std::fs::read_to_string(run.dir.join("result.json")) {
            Ok(text) => print!("{text}"),
            Err(e) => eprintln!("gnome-desktop-mcp: cannot read result.json: {e}"),
        }
    } else {
        println!("recipe {:?}: {}", snapshot.name, snapshot.status.name());
        println!("folder: {}", snapshot.output_dir);
        println!(
            "steps run: {}, time: {} ms",
            snapshot.steps_done, snapshot.elapsed_ms
        );
        if let Some(failure) = &snapshot.failure {
            println!(
                "failed at step {} ({}): [{}] {}",
                failure.step, failure.action, failure.code, failure.message
            );
        }
        if let Some(error) = &snapshot.error {
            println!("error: [{}] {}", error.code, error.message);
        }
        for file in &snapshot.files {
            println!("file: {file}");
        }
    }
    if let Some(code) = by_signal {
        return code;
    }
    match snapshot.status {
        RunStatus::Passed => EXIT_PASSED,
        _ => EXIT_FAILED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pairs(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn vars_split_at_the_first_equals_sign() {
        let map = parse_vars(&pairs(&["a=1", "b=x=y", "c="])).unwrap();
        assert_eq!(map["a"], "1");
        assert_eq!(map["b"], "x=y");
        assert_eq!(map["c"], "");
    }

    #[test]
    fn bad_vars_are_refused_without_quoting_the_value() {
        assert!(parse_vars(&pairs(&["novalue"])).is_err());
        assert!(parse_vars(&pairs(&["1bad=x"])).is_err());
        let e = parse_vars(&pairs(&["a=1", "a=2"])).unwrap_err();
        assert!(e.contains("more than once"));
        assert!(!e.contains('2'));
    }
}
