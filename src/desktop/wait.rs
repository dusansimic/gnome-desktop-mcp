//! Waiting for something to happen on a desktop. A wait that runs out of time is a normal
//! result (`matched: false`), not an error: the caller decides what that means.
//!
//! Conditions live here so every tool and recipe step shares them.

use std::future::Future;
use std::time::{Duration, Instant};

use super::Desktop;
use crate::error::{Error, Result};
use crate::shell::Window;
use crate::ui::{Element, FindOptions, Limits, Query, Target};

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest wait. Clients give up on a call after about 30 seconds.
pub const MAX_TIMEOUT: Duration = Duration::from_secs(25);
/// How often the window list is read, and the pause between two searches of the tree.
const POLL: Duration = Duration::from_millis(100);
/// The least time a search of the tree is given, even near the end of a wait.
const MIN_SEARCH: Duration = Duration::from_millis(500);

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
    /// No window with this id exists. A window that is already gone matches at once.
    WindowGone { window_id: u64 },
    /// An element that matches the query is showing.
    ElementAppears(Query),
    /// The element is not showing any more, or does not exist. An app that does not answer
    /// does not count as gone.
    ElementGone(Target),
    /// The text of the element contains `contains`, ignoring case. For a query that matches
    /// several elements, one of them is enough. The query must not have a `text` filter of
    /// its own.
    ElementText { target: Target, contains: String },
}

#[derive(Debug, Clone)]
pub struct Waited {
    pub matched: bool,
    /// How long the wait took.
    pub elapsed: Duration,
    /// The window that matched, for a window condition.
    pub window: Option<Window>,
    /// The element that matched, for a condition that finds one.
    pub element: Option<Element>,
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
            Self::WindowGone { .. } => {}
            Self::ElementAppears(query) => query.validate_for_target()?,
            Self::ElementGone(target) => target.validate()?,
            Self::ElementText { target, contains } => {
                if contains.is_empty() {
                    return bad("the text to wait for is empty".into());
                }
                target.validate()?;
                if matches!(target, Target::Query(q) if q.text.is_some()) {
                    return bad(
                        "the element query has a text filter; give the text to wait for as contains only"
                            .into(),
                    );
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
        if matches!(
            condition,
            Condition::ElementAppears(_)
                | Condition::ElementGone(_)
                | Condition::ElementText { .. }
        ) {
            self.ensure_accessibility().await?;
        }
        let started = Instant::now();
        let mut element = None;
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
            Condition::Still { monitor, quiet } => {
                // Apps and the Shell catch up first, or an app that is busy for longer than
                // `quiet` would count as a screen that is still. The quiet time stays the
                // caller's.
                let index = self.capture.still_monitor(*monitor)?;
                let caught_up = async {
                    let pids = self.pids_on(index).await?;
                    self.catch_up(&pids, started, timeout, *quiet).await
                };
                let caught_up = self.alive(caught_up).await?;
                let still = self
                    .capture
                    .wait_still_after(index, started, *quiet, timeout, Some(caught_up))
                    .await?;
                (still, None)
            }
            Condition::WindowGone { window_id } => {
                let gone = self
                    .poll(timeout, |_| async {
                        let windows = self.windows().await?;
                        Ok(windows.iter().all(|w| w.id != *window_id).then_some(()))
                    })
                    .await?;
                (gone.is_some(), None)
            }
            Condition::ElementAppears(query) => {
                element = self
                    .poll(timeout, |limits| self.appears(query, limits))
                    .await?;
                (element.is_some(), None)
            }
            Condition::ElementGone(target) => {
                let gone = self
                    .poll(timeout, |limits| self.vanished(target, limits))
                    .await?;
                (gone.is_some(), None)
            }
            Condition::ElementText { target, contains } => {
                element = self
                    .poll(timeout, |limits| self.has_text(target, contains, limits))
                    .await?;
                (element.is_some(), None)
            }
        };
        Ok(Waited {
            matched,
            elapsed: started.elapsed(),
            window,
            element,
        })
    }

    /// Calls `check` until it finds something or `timeout` has passed, with a pause between
    /// the calls. Each call is told how long it may take. A search that an app answers too
    /// late for is not an error: the next call tries again. The wait ends with
    /// [`Error::DesktopClosed`] when the desktop dies, and when the future is dropped.
    async fn poll<T, F, Fut>(&self, timeout: Duration, mut check: F) -> Result<Option<T>>
    where
        F: FnMut(Limits) -> Fut,
        Fut: Future<Output = Result<Option<T>>>,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.alive(check(search_limits(left))).await {
                Ok(Some(found)) => return Ok(Some(found)),
                Ok(None) | Err(Error::Timeout { .. }) => {}
                Err(e) => return Err(e),
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(POLL.min(deadline - now)).await;
        }
    }

    async fn appears(&self, query: &Query, limits: Limits) -> Result<Option<Element>> {
        let options = FindOptions {
            include_hidden: false,
            limit: 1,
        };
        Ok(self
            .ui
            .search(query, &options, &limits)
            .await?
            .elements
            .pop())
    }

    async fn vanished(&self, target: &Target, limits: Limits) -> Result<Option<()>> {
        match target {
            Target::Query(query) => {
                let options = FindOptions {
                    include_hidden: false,
                    limit: 1,
                };
                let found = self.ui.search(query, &options, &limits).await?;
                // An app that did not answer may still have the element.
                Ok((found.elements.is_empty() && found.timed_out.is_empty()).then_some(()))
            }
            Target::Id(id) => match self.ui.locate_id(id, &Default::default(), &limits).await {
                Ok(located) => Ok(located.is_none_or(|l| !l.element.showing()).then_some(())),
                Err(Error::ElementGone(_)) => Ok(Some(())),
                Err(e) => Err(e),
            },
        }
    }

    async fn has_text(
        &self,
        target: &Target,
        contains: &str,
        limits: Limits,
    ) -> Result<Option<Element>> {
        match target {
            Target::Query(query) => {
                let query = Query {
                    text: Some(contains.to_owned()),
                    ..query.clone()
                };
                self.appears(&query, limits).await
            }
            Target::Id(id) => {
                let filter = crate::ui::tree::Filter {
                    text: Some(contains.to_lowercase()),
                    ..Default::default()
                };
                match self.ui.locate_id(id, &filter, &limits).await {
                    Ok(located) => Ok(located.map(|l| l.element)),
                    // The element is not there yet, or not there any more: keep waiting.
                    Err(Error::ElementGone(_)) => Ok(None),
                    Err(e) => Err(e),
                }
            }
        }
    }
}

/// The limits of one search while waiting `left`: the usual ones, but never so little time
/// that nothing can be read.
fn search_limits(left: Duration) -> Limits {
    let usual = Limits::default();
    let total = left.clamp(MIN_SEARCH, usual.total_timeout);
    Limits {
        total_timeout: total,
        app_timeout: usual.app_timeout.min(total),
        ..usual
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

    fn label(name: &str) -> Query {
        Query {
            role: Some("label".into()),
            name: Some(name.into()),
            ..Default::default()
        }
    }

    #[test]
    fn element_conditions_are_checked_before_waiting() {
        let ten = DEFAULT_TIMEOUT;
        let id = Target::Id("tok@:1.2~x".into());
        for good in [
            Condition::WindowGone { window_id: 4 },
            Condition::ElementAppears(label("done")),
            Condition::ElementGone(id.clone()),
            Condition::ElementGone(Target::Query(label("done"))),
            Condition::ElementText {
                target: id.clone(),
                contains: "ok".into(),
            },
        ] {
            assert!(good.validate(ten).is_ok(), "{good:?}");
            assert!(good.validate(MAX_TIMEOUT).is_ok(), "{good:?}");
            assert!(good.validate(MAX_TIMEOUT + ms(1)).is_err(), "{good:?}");
        }
        for bad in [
            Condition::ElementAppears(Query::default()),
            Condition::ElementAppears(Query {
                window_id: Some(1),
                ..Default::default()
            }),
            Condition::ElementAppears(Query {
                role: Some("no such role".into()),
                ..Default::default()
            }),
            Condition::ElementGone(Target::Id(String::new())),
            Condition::ElementGone(Target::Query(Query::default())),
            Condition::ElementText {
                target: id.clone(),
                contains: String::new(),
            },
            // The text to wait for is `contains`; a text filter would say it twice.
            Condition::ElementText {
                target: Target::Query(Query {
                    text: Some("a".into()),
                    ..label("x")
                }),
                contains: "b".into(),
            },
        ] {
            assert_eq!(
                bad.validate(ten).unwrap_err().code(),
                "invalid_argument",
                "{bad:?}"
            );
        }
    }
}
