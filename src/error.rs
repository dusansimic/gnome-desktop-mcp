//! One error type for the library. Every variant has a stable [`Error::code`] that
//! callers (the MCP tools, later) can match on.

use std::future::Future;
use std::io;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the desktop could not be started: {0}")]
    StartupFailed(String),
    #[error("the desktop is closed")]
    DesktopClosed,
    /// GNOME ended the remote control session: the user pressed the stop button in the
    /// top bar, or the screen was locked. Only used for a live desktop.
    #[error(
        "GNOME ended the remote control session (the user pressed the stop button in the top bar, or the screen was locked)"
    )]
    SessionEnded,
    /// The lock screen is active, and GNOME does not allow remote control behind it.
    #[error("the screen is locked, and GNOME does not allow remote control while it is")]
    DesktopLocked,
    /// A live desktop was asked for, but the server does not have `--allow-live`.
    #[error("live mode is not allowed: this server was started without --allow-live")]
    LiveNotAllowed,
    #[error("a live desktop is already open on this session")]
    LiveAlreadyOpen,
    /// A monitor was added, removed or changed after the desktop was opened.
    #[error("the monitors changed after the desktop was opened: {0}")]
    MonitorsChanged(String),
    #[error("accessibility is off on this desktop: {0}")]
    AccessibilityOff(String),
    #[error("there is no desktop {0:?}")]
    UnknownDesktop(String),
    /// The caller gave up (its future was dropped) or the desktop is closing.
    #[error("the operation was cancelled")]
    Cancelled,
    #[error("at most {0} isolated desktops can be open in one process")]
    TooManyDesktops(usize),
    #[error("point ({x}, {y}) is outside every monitor")]
    OutOfBounds { x: f64, y: f64 },
    #[error("the region {0} does not lie on one monitor")]
    RegionOutOfBounds(String),
    #[error("pointer is at ({actual_x}, {actual_y}) instead of ({expected_x}, {expected_y})")]
    PointerMismatch {
        expected_x: i32,
        expected_y: i32,
        actual_x: i32,
        actual_y: i32,
    },
    #[error("invalid key {key:?}: {reason}")]
    InvalidKey { key: String, reason: String },
    #[error("the active layout {layout:?} has no key for {key}")]
    KeyUnavailable { key: String, layout: String },
    #[error("the clipboard failed: {0}")]
    Clipboard(String),
    /// The clipboard holds something that a paste would destroy and that cannot be saved
    /// whole, so the paste was not done.
    #[error("the paste was not done, because it would destroy the clipboard: {0}")]
    ClipboardWouldBeLost(String),
    #[error("capture failed: {0}")]
    Capture(String),
    #[error("there is no screenshot {0}; only the most recent ones are remembered")]
    UnknownShot(u64),
    #[error("there is no window {0}")]
    WindowNotFound(u64),
    #[error("monitor {0} is already being recorded")]
    RecordingActive(usize),
    #[error(
        "there is no recording {0:?}; it was collected already, or it ended long ago and was forgotten (its file is kept)"
    )]
    UnknownRecording(String),
    #[error("{} already exists and is not overwritten", .0.display())]
    FileExists(std::path::PathBuf),
    #[error("no application {0:?} is installed on this desktop")]
    AppNotFound(String),
    #[error("cannot start the application: {0}")]
    LaunchFailed(String),
    #[error("the helper extension failed: {0}")]
    Extension(String),
    #[error("accessibility: {0}")]
    Accessibility(String),
    #[error("no element matches {0}")]
    ElementNotFound(String),
    #[error("{0}")]
    ElementAmbiguous(String),
    #[error("the element {0:?} does not exist any more")]
    ElementGone(String),
    #[error("the element cannot be clicked: {0}")]
    ElementNotClickable(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("no window matches {0}")]
    NoWindowMatches(String),
    /// A recipe is running on the desktop, so manual input would mix with its steps.
    #[error("recipe run {0} is running on this desktop")]
    DesktopBusy(String),
    #[error("the recipe is not valid: {0}")]
    InvalidRecipe(String),
    #[error("there is no recipe run {0:?}")]
    UnknownRun(String),
    #[error("{0}")]
    AssertionFailed(String),
    /// A step with `on_late: fail` started too long after its planned time.
    #[error("the step started {late_ms} ms after its planned time")]
    StepLate { late_ms: u64 },
    #[error("timed out after {seconds:.1}s: {what}")]
    Timeout { what: String, seconds: f64 },
    #[error("D-Bus: {0}")]
    Dbus(#[from] zbus::Error),
    #[error("D-Bus: {0}")]
    DbusFdo(#[from] zbus::fdo::Error),
    #[error("I/O: {0}")]
    Io(#[from] io::Error),
}

pub type Result<T> = std::result::Result<T, Error>;

/// How long a single call to Mutter or the helper extension may take.
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Runs a fallible future with a deadline; `what` names the call in the timeout error.
pub(crate) async fn within<T, E: Into<Error>>(
    what: &str,
    limit: Duration,
    call: impl Future<Output = std::result::Result<T, E>>,
) -> Result<T> {
    match tokio::time::timeout(limit, call).await {
        Ok(result) => result.map_err(Into::into),
        Err(_) => Err(Error::Timeout {
            what: what.to_owned(),
            seconds: limit.as_secs_f64(),
        }),
    }
}

impl Error {
    /// A short, stable name for the kind of failure.
    pub fn code(&self) -> &'static str {
        match self {
            Self::StartupFailed(_) => "startup_failed",
            Self::DesktopClosed | Self::SessionEnded => "desktop_closed",
            Self::DesktopLocked => "desktop_locked",
            Self::LiveNotAllowed => "live_not_allowed",
            Self::LiveAlreadyOpen => "live_already_open",
            Self::MonitorsChanged(_) => "monitors_changed",
            Self::AccessibilityOff(_) => "accessibility_off",
            Self::UnknownDesktop(_) => "unknown_desktop",
            Self::Cancelled => "cancelled",
            Self::TooManyDesktops(_) => "too_many_desktops",
            Self::OutOfBounds { .. } => "out_of_bounds",
            Self::RegionOutOfBounds(_) => "out_of_bounds",
            Self::PointerMismatch { .. } => "pointer_mismatch",
            Self::InvalidKey { .. } => "invalid_key",
            Self::KeyUnavailable { .. } => "key_unavailable",
            Self::Clipboard(_) => "clipboard_failed",
            Self::ClipboardWouldBeLost(_) => "clipboard_would_be_lost",
            Self::Capture(_) => "capture_failed",
            Self::UnknownShot(_) => "unknown_shot",
            Self::WindowNotFound(_) => "window_not_found",
            Self::RecordingActive(_) => "recording_active",
            Self::UnknownRecording(_) => "unknown_recording",
            Self::FileExists(_) => "file_exists",
            Self::AppNotFound(_) => "app_not_found",
            Self::LaunchFailed(_) => "launch_failed",
            Self::Extension(_) => "extension_failed",
            Self::Accessibility(_) => "accessibility_failed",
            Self::ElementNotFound(_) => "element_not_found",
            Self::ElementAmbiguous(_) => "element_ambiguous",
            Self::ElementGone(_) => "element_gone",
            Self::ElementNotClickable(_) => "element_not_clickable",
            Self::InvalidArgument(_) => "invalid_argument",
            Self::NoWindowMatches(_) => "window_not_found",
            Self::DesktopBusy(_) => "desktop_busy",
            Self::InvalidRecipe(_) => "invalid_recipe",
            Self::UnknownRun(_) => "unknown_run",
            Self::AssertionFailed(_) => "assertion_failed",
            Self::StepLate { .. } => "step_late",
            Self::Timeout { .. } => "timeout",
            Self::Dbus(_) | Self::DbusFdo(_) => "dbus_error",
            Self::Io(_) => "io_error",
        }
    }
}

/// One error of every kind with its code, for tests that must cover all of them.
#[cfg(test)]
pub(crate) fn examples() -> Vec<(Error, &'static str)> {
    vec![
        (Error::StartupFailed("x".into()), "startup_failed"),
        (Error::DesktopClosed, "desktop_closed"),
        (Error::SessionEnded, "desktop_closed"),
        (Error::DesktopLocked, "desktop_locked"),
        (Error::LiveNotAllowed, "live_not_allowed"),
        (Error::LiveAlreadyOpen, "live_already_open"),
        (Error::MonitorsChanged("x".into()), "monitors_changed"),
        (Error::AccessibilityOff("x".into()), "accessibility_off"),
        (Error::UnknownDesktop("x".into()), "unknown_desktop"),
        (Error::Cancelled, "cancelled"),
        (Error::AppNotFound("x".into()), "app_not_found"),
        (Error::LaunchFailed("x".into()), "launch_failed"),
        (Error::TooManyDesktops(4), "too_many_desktops"),
        (Error::OutOfBounds { x: 1.0, y: 2.0 }, "out_of_bounds"),
        (
            Error::PointerMismatch {
                expected_x: 1,
                expected_y: 2,
                actual_x: 3,
                actual_y: 4,
            },
            "pointer_mismatch",
        ),
        (
            Error::KeyUnavailable {
                key: "v".into(),
                layout: "rs".into(),
            },
            "key_unavailable",
        ),
        (Error::Clipboard("x".into()), "clipboard_failed"),
        (
            Error::ClipboardWouldBeLost("x".into()),
            "clipboard_would_be_lost",
        ),
        (Error::RegionOutOfBounds("x".into()), "out_of_bounds"),
        (Error::Capture("x".into()), "capture_failed"),
        (Error::UnknownShot(3), "unknown_shot"),
        (Error::WindowNotFound(3), "window_not_found"),
        (Error::RecordingActive(0), "recording_active"),
        (Error::UnknownRecording("x".into()), "unknown_recording"),
        (Error::FileExists("/a".into()), "file_exists"),
        (
            Error::InvalidKey {
                key: "x".into(),
                reason: "y".into(),
            },
            "invalid_key",
        ),
        (Error::Extension("x".into()), "extension_failed"),
        (Error::Accessibility("x".into()), "accessibility_failed"),
        (Error::ElementNotFound("x".into()), "element_not_found"),
        (Error::ElementAmbiguous("x".into()), "element_ambiguous"),
        (Error::ElementGone("x".into()), "element_gone"),
        (
            Error::ElementNotClickable("x".into()),
            "element_not_clickable",
        ),
        (Error::InvalidArgument("x".into()), "invalid_argument"),
        (Error::NoWindowMatches("x".into()), "window_not_found"),
        (Error::DesktopBusy("r-1".into()), "desktop_busy"),
        (Error::InvalidRecipe("x".into()), "invalid_recipe"),
        (Error::UnknownRun("x".into()), "unknown_run"),
        (Error::AssertionFailed("x".into()), "assertion_failed"),
        (Error::StepLate { late_ms: 5 }, "step_late"),
        (Error::Io(io::Error::other("x")), "io_error"),
        (Error::Dbus(zbus::Error::Failure("x".into())), "dbus_error"),
        (
            Error::DbusFdo(zbus::fdo::Error::Failed("x".into())),
            "dbus_error",
        ),
        (
            Error::Timeout {
                what: "x".into(),
                seconds: 1.0,
            },
            "timeout",
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_stable() {
        let cases = examples();
        for (error, code) in cases {
            assert_eq!(error.code(), code, "{error}");
        }
    }

    #[test]
    fn messages_name_the_problem() {
        let e = Error::PointerMismatch {
            expected_x: 640,
            expected_y: 400,
            actual_x: 640,
            actual_y: 0,
        };
        assert_eq!(
            e.to_string(),
            "pointer is at (640, 0) instead of (640, 400)"
        );
    }
}
