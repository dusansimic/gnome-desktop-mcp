//! Waiting for something to happen on a desktop. A wait that runs out of time is a normal
//! result (`matched: false`), not an error: the caller decides what that means.
//!
//! Conditions live here so every tool and recipe step shares them; later phases add the
//! ones that need the accessibility tree.

use std::time::{Duration, Instant};

use super::Desktop;
use crate::error::{Error, Result};
use crate::shell::Window;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest wait. Clients give up on a call after about 30 seconds.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(25);
/// How often the window list is read.
const POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Condition {
    /// A window exists whose title contains `title` (ignoring case) and whose app id is
    /// `app_id` (ignoring case). At least one of the two is needed.
    Window {
        title: Option<String>,
        app_id: Option<String>,
    },
    /// The monitor showed no new frame for `quiet`. `None` is the primary monitor.
    Still {
        monitor: Option<usize>,
        quiet: Duration,
    },
}

#[derive(Debug, Clone)]
pub struct Waited {
    pub matched: bool,
    /// How long the wait took.
    pub elapsed: Duration,
    /// The window that matched, for a window condition.
    pub window: Option<Window>,
}

impl Condition {
    /// Checks the condition against the longest time it may wait.
    pub fn validate(&self, timeout: Duration) -> Result<()> {
        let bad = |msg: String| Err(Error::InvalidArgument(msg));
        if timeout > MAX_TIMEOUT {
            return bad(format!(
                "the timeout is at most {} seconds",
                MAX_TIMEOUT.as_secs()
            ));
        }
        match self {
            Self::Window { title, app_id } => {
                if title.is_none() && app_id.is_none() {
                    return bad("a window condition needs a title or an app id".into());
                }
                if title.as_deref() == Some("") {
                    return bad("the window title to wait for is empty".into());
                }
            }
            Self::Still { quiet, .. } => {
                if quiet.is_zero() {
                    return bad("the time the screen must stay still is zero".into());
                }
                if *quiet > timeout {
                    return bad(format!(
                        "the screen must stay still for {} ms, but the timeout is {} ms, so it could never match",
                        quiet.as_millis(),
                        timeout.as_millis()
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Whether `window` has this title part and this app id.
pub fn window_matches(window: &Window, title: Option<&str>, app_id: Option<&str>) -> bool {
    title.is_none_or(|t| window.title.to_lowercase().contains(&t.to_lowercase()))
        && app_id.is_none_or(|a| window.app_id.eq_ignore_ascii_case(a))
}

impl Desktop {
    /// Waits for `condition`, at most `timeout`. Dropping the future stops the wait.
    pub async fn wait_for(&self, condition: &Condition, timeout: Duration) -> Result<Waited> {
        condition.validate(timeout)?;
        let started = Instant::now();
        let (matched, window) = match condition {
            Condition::Window { title, app_id } => {
                let deadline = started + timeout;
                loop {
                    let windows = self.windows().await?;
                    let found = windows
                        .into_iter()
                        .find(|w| window_matches(w, title.as_deref(), app_id.as_deref()));
                    if found.is_some() {
                        break (true, found);
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        break (false, None);
                    }
                    tokio::time::sleep(POLL.min(deadline - now)).await;
                }
            }
            Condition::Still { monitor, quiet } => (
                self.capture.wait_still(*monitor, *quiet, timeout).await?,
                None,
            ),
        };
        Ok(Waited {
            matched,
            elapsed: started.elapsed(),
            window,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(title: &str, app_id: &str) -> Window {
        Window {
            id: 1,
            title: title.to_owned(),
            app_id: app_id.to_owned(),
            pid: 1,
            focused: false,
            monitor: 0,
            frame: [0; 4],
            buffer: [0; 4],
        }
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn titles_match_as_substrings_without_regard_to_case() {
        let w = window("New Document (Draft) - Text Editor", "org.gnome.TextEditor");
        assert!(window_matches(&w, Some("text editor"), None));
        assert!(window_matches(&w, Some("Draft"), None));
        assert!(!window_matches(&w, Some("Calculator"), None));
        assert!(window_matches(&w, None, None));
    }

    #[test]
    fn app_ids_match_whole_and_both_conditions_must_hold() {
        let w = window("Text Editor", "org.gnome.TextEditor");
        assert!(window_matches(&w, None, Some("org.gnome.texteditor")));
        assert!(!window_matches(&w, None, Some("org.gnome")));
        assert!(window_matches(
            &w,
            Some("editor"),
            Some("org.gnome.TextEditor")
        ));
        assert!(!window_matches(
            &w,
            Some("other"),
            Some("org.gnome.TextEditor")
        ));
    }

    #[test]
    fn conditions_are_checked_before_waiting() {
        let ten = DEFAULT_TIMEOUT;
        let by_title = Condition::Window {
            title: Some("x".into()),
            app_id: None,
        };
        assert!(by_title.validate(ten).is_ok());
        assert!(by_title.validate(MAX_TIMEOUT).is_ok());
        assert_eq!(
            by_title.validate(MAX_TIMEOUT + ms(1)).unwrap_err().code(),
            "invalid_argument"
        );
        for bad in [
            Condition::Window {
                title: None,
                app_id: None,
            },
            Condition::Window {
                title: Some(String::new()),
                app_id: None,
            },
            Condition::Still {
                monitor: None,
                quiet: Duration::ZERO,
            },
            Condition::Still {
                monitor: None,
                quiet: ten + ms(1),
            },
        ] {
            assert_eq!(
                bad.validate(ten).unwrap_err().code(),
                "invalid_argument",
                "{bad:?}"
            );
        }
        let still = Condition::Still {
            monitor: Some(0),
            quiet: ten,
        };
        assert!(still.validate(ten).is_ok());
    }
}
