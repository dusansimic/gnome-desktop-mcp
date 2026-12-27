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
    #[error("at most {0} isolated desktops can be open in one process")]
    TooManyDesktops(usize),
    #[error("point ({x}, {y}) is outside every monitor")]
    OutOfBounds { x: f64, y: f64 },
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
    #[error("the helper extension failed: {0}")]
    Extension(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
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
            Self::DesktopClosed => "desktop_closed",
            Self::TooManyDesktops(_) => "too_many_desktops",
            Self::OutOfBounds { .. } => "out_of_bounds",
            Self::PointerMismatch { .. } => "pointer_mismatch",
            Self::InvalidKey { .. } => "invalid_key",
            Self::KeyUnavailable { .. } => "key_unavailable",
            Self::Clipboard(_) => "clipboard_failed",
            Self::Extension(_) => "extension_failed",
            Self::InvalidArgument(_) => "invalid_argument",
            Self::Timeout { .. } => "timeout",
            Self::Dbus(_) | Self::DbusFdo(_) => "dbus_error",
            Self::Io(_) => "io_error",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_stable() {
        let cases: Vec<(Error, &str)> = vec![
            (Error::StartupFailed("x".into()), "startup_failed"),
            (Error::DesktopClosed, "desktop_closed"),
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
                Error::Timeout {
                    what: "x".into(),
                    seconds: 1.0,
                },
                "timeout",
            ),
        ];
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
