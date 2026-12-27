//! What a recipe is, after it was read and checked: a desktop, a clock and a list of steps.
//!
//! The types hold library types where the tools have them (`Spot`, `Condition`,
//! `ScreenshotOptions`...), so a step calls the same code as the matching tool.

use std::path::PathBuf;
use std::time::Duration;

use crate::capture::screenshot::ScreenshotOptions;
use crate::desktop::{AppTarget, Condition, DesktopOptions, Spot};
use crate::input::{Button, Modifier, Scroll, TypeOptions};

use super::problem::Loc;

/// The only version of the format so far.
pub const VERSION: u32 = 1;

/// The gap between two steps when the file gives no `every`.
pub const DEFAULT_EVERY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq)]
pub struct Recipe {
    /// Safe as a directory name.
    pub name: String,
    pub desktop: DesktopOptions,
    /// Run on the real desktop of the user (`desktop.mode: live`). Then `desktop` holds only
    /// defaults, which are not used.
    pub live: bool,
    /// The gap between the starts of two steps.
    pub every: Duration,
    pub repeat: Repeat,
    /// Record the whole run.
    pub record: bool,
    pub steps: Vec<Step>,
    /// Texts that must never appear in a result or a log: variable values and typed text.
    pub secrets: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Repeat {
    pub times: u32,
    /// The time between the starts of two repeats. Present when `times` is above 1.
    pub every: Option<Duration>,
}

impl Default for Repeat {
    fn default() -> Self {
        Self {
            times: 1,
            every: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// Counted from 1, as in the file.
    pub number: usize,
    pub name: Option<String>,
    pub action: Action,
    pub timing: Timing,
    pub on_late: OnLate,
    pub continue_on_error: bool,
    pub loc: Loc,
}

/// When a step starts. Both unset: after the gap of the recipe.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Timing {
    /// From the planned start of the previous step; from the end of a launch, a wait_for
    /// or an assert.
    pub after: Option<Duration>,
    /// From the start of the repeat.
    pub at: Option<Duration>,
}

/// What to do with a step that starts late.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum OnLate {
    #[default]
    Run,
    Skip,
    Fail,
}

impl OnLate {
    pub fn name(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Skip => "skip",
            Self::Fail => "fail",
        }
    }
}

/// A window that is known by what a recipe can know: part of its title, or its app id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowMatch {
    pub title: Option<String>,
    pub app_id: Option<String>,
}

impl WindowMatch {
    pub fn matches(&self, window: &crate::shell::Window) -> bool {
        crate::desktop::wait::window_matches(window, self.title.as_deref(), self.app_id.as_deref())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Launch {
        target: AppTarget,
        cwd: Option<PathBuf>,
        env: Vec<(String, String)>,
    },
    Activate(WindowMatch),
    Move {
        spot: Spot,
        duration: Option<Duration>,
    },
    Click {
        spot: Spot,
        button: Button,
        count: u32,
        modifiers: Vec<Modifier>,
    },
    Drag {
        from: Spot,
        to: Spot,
        button: Button,
        duration: Duration,
    },
    Scroll {
        spot: Option<Spot>,
        amount: Scroll,
    },
    Type {
        text: String,
        options: TypeOptions,
    },
    Press(String),
    Screenshot {
        /// Part of the file name, safe as one.
        name: String,
        window: Option<WindowMatch>,
        options: ScreenshotOptions,
    },
    RecordStart {
        fps: u32,
        max_duration: Duration,
    },
    RecordStop,
    WaitFor(Wait),
    Assert(Wait),
    Sleep(Duration),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Wait {
    pub what: WaitWhat,
    pub timeout: Duration,
}

#[derive(Debug, Clone, PartialEq)]
pub enum WaitWhat {
    /// A window appears.
    Window(WindowMatch),
    /// A window is gone. It is looked up when the step runs.
    WindowGone(WindowMatch),
    /// Stillness of the screen, or something about an element.
    Condition(Condition),
}

/// The kind of an action, known even when its body has a problem.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ActionKind {
    Launch,
    Activate,
    Move,
    Click,
    Drag,
    Scroll,
    Type,
    Press,
    Screenshot,
    RecordStart,
    RecordStop,
    WaitFor,
    Assert,
    Sleep,
}

impl ActionKind {
    pub const ALL: [Self; 14] = [
        Self::Launch,
        Self::Activate,
        Self::Move,
        Self::Click,
        Self::Drag,
        Self::Scroll,
        Self::Type,
        Self::Press,
        Self::Screenshot,
        Self::RecordStart,
        Self::RecordStop,
        Self::WaitFor,
        Self::Assert,
        Self::Sleep,
    ];

    /// The key of the step in the file.
    pub fn name(self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Activate => "activate",
            Self::Move => "move",
            Self::Click => "click",
            Self::Drag => "drag",
            Self::Scroll => "scroll",
            Self::Type => "type",
            Self::Press => "press",
            Self::Screenshot => "screenshot",
            Self::RecordStart => "record_start",
            Self::RecordStop => "record_stop",
            Self::WaitFor => "wait_for",
            Self::Assert => "assert",
            Self::Sleep => "sleep",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.name() == name)
    }
}

impl Action {
    pub fn kind(&self) -> ActionKind {
        match self {
            Self::Launch { .. } => ActionKind::Launch,
            Self::Activate(_) => ActionKind::Activate,
            Self::Move { .. } => ActionKind::Move,
            Self::Click { .. } => ActionKind::Click,
            Self::Drag { .. } => ActionKind::Drag,
            Self::Scroll { .. } => ActionKind::Scroll,
            Self::Type { .. } => ActionKind::Type,
            Self::Press(_) => ActionKind::Press,
            Self::Screenshot { .. } => ActionKind::Screenshot,
            Self::RecordStart { .. } => ActionKind::RecordStart,
            Self::RecordStop => ActionKind::RecordStop,
            Self::WaitFor(_) => ActionKind::WaitFor,
            Self::Assert(_) => ActionKind::Assert,
            Self::Sleep(_) => ActionKind::Sleep,
        }
    }

    pub fn name(&self) -> &'static str {
        self.kind().name()
    }

    /// How long the step occupies the clock when its length is known beforehand.
    pub fn planned_length(&self) -> Duration {
        match self {
            Self::Sleep(d) => *d,
            _ => Duration::ZERO,
        }
    }
}

impl Step {
    pub fn facts(&self) -> StepFacts {
        StepFacts {
            number: self.number,
            kind: self.action.kind(),
            length: self.action.planned_length(),
            timing: self.timing,
            loc: self.loc,
        }
    }
}

/// What the timing rules and the checks across steps need to know about a step. Also
/// available for a step whose body has a problem, so that more problems are found at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StepFacts {
    pub number: usize,
    pub kind: ActionKind,
    /// Known length: only `sleep` has one.
    pub length: Duration,
    pub timing: Timing,
    pub loc: Loc,
}
