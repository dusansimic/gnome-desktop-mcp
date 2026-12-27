//! What a run reports: one record per step, and the result of the whole run (`result.json`).
//!
//! Nothing in here may hold typed text or the value of a variable. Error messages pass
//! through [`Redactor`], and messages that quote what the caller wrote (a window title, an
//! element name, a key) are replaced by a sentence that quotes nothing.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;

use crate::error::Error;

/// Version of the layout of `result.json`.
pub const RESULT_VERSION: u32 = 1;

/// Milliseconds with microsecond precision, for times in a result.
pub fn ms(d: Duration) -> f64 {
    (d.as_secs_f64() * 1e6).round() / 1e3
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum StepStatus {
    Passed,
    Failed,
    /// Late, with `on_late: skip`.
    Skipped,
    /// The run was cancelled while the step ran.
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StepError {
    pub code: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct StepRecord {
    pub step: usize,
    /// Counted from 1.
    pub repeat: u32,
    pub action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub planned_ms: f64,
    /// `None` for a step that was skipped, or never started.
    pub started_ms: Option<f64>,
    pub ended_ms: Option<f64>,
    /// How long after its planned time the step started (or was skipped). Never negative.
    pub late_ms: f64,
    pub status: StepStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<StepError>,
    /// The step failed, and `continue_on_error` let the run go on.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub continued: bool,
    /// Files this step wrote, relative to the folder of the run.
    pub files: Vec<String>,
    /// A few facts about what the step did. Never text that was typed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct RepeatRecord {
    pub repeat: u32,
    pub planned_ms: f64,
    pub started_ms: f64,
    /// How long the repeat waited for the one before it to end. Zero if it was on time.
    pub late_ms: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RunStatus {
    /// The desktop is being opened.
    Starting,
    Running,
    Passed,
    /// A step failed, or `on_late: fail` stopped the run.
    Failed,
    Cancelled,
    /// The run could not start or finish its work, for example no desktop could be opened.
    Error,
}

impl RunStatus {
    pub fn is_finished(self) -> bool {
        !matches!(self, Self::Starting | Self::Running)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Passed => "passed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Failure {
    pub step: usize,
    pub repeat: u32,
    pub action: &'static str,
    pub code: String,
    pub message: String,
    /// Where the screen was when the step failed, relative to the folder of the run.
    pub screenshot: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RunResult {
    pub result_version: u32,
    pub tool_version: &'static str,
    pub recipe_version: u32,
    pub run_id: String,
    pub name: String,
    pub status: RunStatus,
    /// UTC, RFC 3339.
    pub started_at: String,
    /// From the first step to the end of the run, without opening and closing the desktop.
    pub duration_ms: f64,
    pub desktop_id: Option<String>,
    /// The run opened the desktop itself, and closed it again.
    pub opened_desktop: bool,
    pub repeats: Vec<RepeatRecord>,
    pub steps: Vec<StepRecord>,
    /// Steps that failed and were passed because of `continue_on_error`.
    pub ignored_failures: usize,
    pub failure: Option<Failure>,
    /// A problem of the run itself, outside the steps.
    pub error: Option<StepError>,
    /// Every file of the run, relative to its folder.
    pub files: Vec<String>,
}

/// Writes `result.json` into `dir`. The first write claims the folder: it fails if a result
/// is there already. Later writes replace the file in one step.
pub fn write(dir: &Path, result: &RunResult, first: bool) -> std::io::Result<()> {
    let mut json = serde_json::to_string_pretty(result).expect("a result serialises");
    json.push('\n');
    let target = dir.join("result.json");
    let mut open = OpenOptions::new();
    open.write(true).mode(0o600);
    if first {
        open.create_new(true);
        let mut file = open.open(&target)?;
        return file.write_all(json.as_bytes());
    }
    let temp = dir.join(".result.json.tmp");
    open.create(true).truncate(true);
    let mut file = open.open(&temp)?;
    file.write_all(json.as_bytes())?;
    file.sync_all()?;
    fs::rename(temp, target)
}

/// Replaces texts that must not be written down.
#[derive(Debug, Clone, Default)]
pub struct Redactor {
    /// Longest first, so that a secret inside another one is not cut in half.
    secrets: Vec<String>,
}

/// A secret of fewer characters than this is not searched for: it would cut ordinary words
/// out of messages. Messages that quote the caller's words are rewritten anyway.
const MIN_SECRET: usize = 3;

impl Redactor {
    pub fn new(secrets: &[String]) -> Self {
        let mut secrets: Vec<String> = secrets
            .iter()
            .filter(|s| s.chars().count() >= MIN_SECRET)
            .cloned()
            .collect();
        secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
        secrets.dedup();
        Self { secrets }
    }

    /// The text with each secret replaced by its length.
    pub fn clean(&self, text: &str) -> String {
        let mut out = text.to_owned();
        for secret in &self.secrets {
            if out.contains(secret.as_str()) {
                out = out.replace(
                    secret.as_str(),
                    &format!("<{} characters>", secret.chars().count()),
                );
            }
        }
        out
    }

    /// A message for a result about `error`.
    pub fn message(&self, error: &Error) -> String {
        let text = match error {
            Error::ElementNotFound(_) => "no element matches the query of this step".to_owned(),
            Error::ElementAmbiguous(_) => {
                "more than one element matches the query of this step".to_owned()
            }
            Error::ElementGone(_) => "the element does not exist any more".to_owned(),
            Error::ElementNotClickable(_) => "the element cannot be clicked".to_owned(),
            Error::NoWindowMatches(_) => {
                "no window matches the title or app id of this step".to_owned()
            }
            Error::AppNotFound(_) => {
                "the application of this step is not installed on the desktop".to_owned()
            }
            Error::InvalidKey { .. } => "the key or chord of this step is not valid".to_owned(),
            Error::KeyUnavailable { layout, .. } => {
                format!("the active layout {layout:?} has no key for a character of the text")
            }
            other => other.to_string(),
        };
        self.clean(&text)
    }

    pub fn step_error(&self, error: &Error) -> StepError {
        StepError {
            code: error.code().to_owned(),
            message: self.message(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redactor() -> Redactor {
        Redactor::new(&[
            "hunter2-secret".to_owned(),
            "ab".to_owned(),
            "hunter2".to_owned(),
        ])
    }

    #[test]
    fn a_secret_becomes_its_length() {
        let r = redactor();
        assert_eq!(
            r.clean("typed hunter2-secret into it"),
            "typed <14 characters> into it"
        );
        // The longer secret goes first, so the shorter one inside it is not cut out.
        assert_eq!(r.clean("hunter2"), "<7 characters>");
        // Two letters are too short to search for.
        assert_eq!(r.clean("ab and cab"), "ab and cab");
        assert_eq!(r.clean("nothing here"), "nothing here");
    }

    #[test]
    fn messages_that_quote_the_caller_say_nothing_of_what_was_quoted() {
        let r = redactor();
        let cases = [
            Error::ElementNotFound("role \"text\", text \"hunter2\"".into()),
            Error::ElementAmbiguous("3 elements: \"hunter2\"".into()),
            Error::ElementGone("hunter2".into()),
            Error::ElementNotClickable("button \"hunter2\": hidden".into()),
            Error::NoWindowMatches("title \"hunter2\"".into()),
            Error::AppNotFound("hunter2".into()),
            Error::InvalidKey {
                key: "hunter2".into(),
                reason: "\"hunter2\" is not a modifier".into(),
            },
            Error::KeyUnavailable {
                key: "'h'".into(),
                layout: "us".into(),
            },
        ];
        for error in cases {
            let message = r.message(&error);
            assert!(!message.contains("hunter2"), "{error:?}: {message}");
            assert!(!message.is_empty());
        }
    }

    #[test]
    fn other_messages_are_cleaned_of_secrets() {
        let r = redactor();
        let e = Error::LaunchFailed("cannot run hunter2-secret".into());
        assert_eq!(
            r.message(&e),
            "cannot start the application: cannot run <14 characters>"
        );
        let e = Error::Timeout {
            what: "the window".into(),
            seconds: 2.0,
        };
        assert_eq!(r.message(&e), "timed out after 2.0s: the window");
    }

    #[test]
    fn times_have_microsecond_precision() {
        assert_eq!(ms(Duration::from_micros(1234)), 1.234);
        assert_eq!(ms(Duration::from_millis(100)), 100.0);
        assert_eq!(ms(Duration::from_nanos(1499)), 0.001);
    }

    #[test]
    fn the_first_write_claims_the_folder_and_later_writes_replace_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut result = RunResult {
            result_version: RESULT_VERSION,
            tool_version: "x",
            recipe_version: 1,
            run_id: "r-1".into(),
            name: "n".into(),
            status: RunStatus::Running,
            started_at: "2026-12-27T00:00:00Z".into(),
            duration_ms: 0.0,
            desktop_id: None,
            opened_desktop: false,
            repeats: vec![],
            steps: vec![],
            ignored_failures: 0,
            failure: None,
            error: None,
            files: vec![],
        };
        write(dir.path(), &result, true).unwrap();
        let again = write(dir.path(), &result, true).unwrap_err();
        assert_eq!(again.kind(), std::io::ErrorKind::AlreadyExists);
        result.status = RunStatus::Passed;
        write(dir.path(), &result, false).unwrap();
        let text = fs::read_to_string(dir.path().join("result.json")).unwrap();
        let value: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["status"], "passed");
        assert!(!dir.path().join(".result.json.tmp").exists());
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(dir.path().join("result.json"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
