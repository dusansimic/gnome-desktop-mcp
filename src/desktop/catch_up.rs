//! Making apps and the Shell catch up before the screen is judged to be still.
//!
//! "No new frame for 100 ms" is not enough. An app that is busy (a click handler that takes
//! 400 ms, a slow machine) sends no frame while it is busy, so a quiet screen can be a
//! screen that has not been drawn yet. Before the quiet time is counted, this module makes
//! sure that every app with a window there has run its main loop since the input arrived
//! (a cheap call on its accessibility root), that the Shell has painted (so the app gets
//! its frame callback), and that the app has run its main loop again.
//!
//! On a desktop with no window there is nothing to catch up with, and the quiet time is
//! counted as before.
//!
//! A reply does not prove that the app painted: GTK paints at a lower priority than it
//! answers on D-Bus. The quiet time that follows covers that, and it grows with how slow
//! the second round trip was (see [`quiet_for`]).
//!
//! A quiet stream can also hide a frame that Mutter did not record (see
//! `Capture::refresh`), so a screenshot of a screen with apps asks for one more frame after
//! the quiet time.

use std::time::{Duration, Instant};

use super::Desktop;
use crate::capture::Rect;
use crate::capture::screenshot::{
    CatchUp, QUIET, SETTLE_LIMIT, Screenshot, ScreenshotOptions, quiet_for,
};
use crate::error::Result;
use crate::shell::Window;
use crate::ui::RoundTrips;

/// The processes to ask: the one of the window if a window is captured, otherwise every
/// process with a window on the monitor. Sorted, with no duplicates.
pub(crate) fn pids_to_ask(windows: &[Window], monitor: Rect, window: Option<u64>) -> Vec<i32> {
    let mut pids: Vec<i32> = windows
        .iter()
        .filter(|w| match window {
            Some(id) => w.id == id,
            None => Rect::from(w.frame).intersect(&monitor).is_some(),
        })
        .map(|w| w.pid)
        .filter(|pid| *pid > 0)
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

impl Desktop {
    /// Makes the apps in `pids` and the Shell catch up, in at most `limit` from `call` less
    /// `reserve` (the time that is left for counting quiet). [`CatchUp::Behind`] if an app
    /// did not answer in time. Accessibility errors never fail the call.
    pub(crate) async fn catch_up(
        &self,
        pids: &[i32],
        call: Instant,
        limit: Duration,
        reserve: Duration,
    ) -> Result<CatchUp> {
        // No app has a window there, so there is nothing to wait for. The Shell is left alone
        // too: making it paint changes what a screenshot of a bare desktop shows.
        if pids.is_empty() {
            return Ok(CatchUp::Done {
                quiet: QUIET,
                apps: false,
            });
        }
        let end = call + limit.saturating_sub(reserve);
        let left = || end.saturating_duration_since(Instant::now());

        let RoundTrips::Answered(_) = self.ui.round_trips(pids, left()).await else {
            return Ok(CatchUp::Behind);
        };
        // The Shell paints, and sends the apps the frame callback for what they committed.
        match tokio::time::timeout(left(), self.shell().wait_frame()).await {
            Ok(painted) => {
                painted?;
            }
            Err(_) => return Ok(CatchUp::Behind),
        }
        let RoundTrips::Answered(trips) = self.ui.round_trips(pids, left()).await else {
            return Ok(CatchUp::Behind);
        };
        // Only the second round trip tells how fast the apps are now. The first one also
        // holds what they were busy with, and that is over.
        Ok(CatchUp::Done {
            quiet: quiet_for(&trips),
            apps: true,
        })
    }

    /// The processes to ask before a screenshot with these options.
    pub(crate) async fn pids_for(&self, options: &ScreenshotOptions) -> Result<Vec<i32>> {
        let windows = self.windows().await?;
        let frame = options
            .window
            .and_then(|id| windows.iter().find(|w| w.id == id))
            .map(|w| Rect::from(w.frame));
        // A window that does not exist is the error of the screenshot itself.
        let Ok((monitor, _)) = self.capture.target(options, frame) else {
            return Ok(Vec::new());
        };
        Ok(pids_to_ask(
            &windows,
            self.capture.monitor_rect(monitor),
            options.window,
        ))
    }

    /// The processes with a window on a monitor, for waiting until it is still.
    pub(crate) async fn pids_on(&self, monitor: usize) -> Result<Vec<i32>> {
        let windows = self.windows().await?;
        Ok(pids_to_ask(
            &windows,
            self.capture.monitor_rect(monitor),
            None,
        ))
    }

    /// A picture of a monitor, a window or a region. With `settle` on, apps and the Shell
    /// catch up first (see the module docs), and the picture has `settled: Some(false)` if
    /// an app does not answer in time. With `settle` off nothing waits.
    pub async fn screenshot(&self, options: ScreenshotOptions) -> Result<Screenshot> {
        let call = Instant::now();
        let caught_up = if options.settle {
            let caught_up = async {
                let pids = self.pids_for(&options).await?;
                self.catch_up(&pids, call, SETTLE_LIMIT, QUIET).await
            };
            Some(self.alive(caught_up).await?)
        } else {
            None
        };
        self.capture
            .screenshot_after(self.shell(), options, call, caught_up)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, pid: i32, frame: [i32; 4]) -> Window {
        Window {
            id,
            title: String::new(),
            app_id: String::new(),
            pid,
            focused: false,
            monitor: 0,
            frame,
            buffer: frame,
        }
    }

    #[test]
    fn a_monitor_asks_every_process_with_a_window_on_it_once() {
        let left = Rect::new(0, 0, 1280, 800);
        let windows = [
            window(1, 30, [10, 10, 200, 100]),
            // A popup of the same process.
            window(2, 30, [50, 50, 20, 20]),
            window(3, 20, [1200, 700, 200, 200]),
            // Entirely on the other monitor.
            window(4, 40, [1300, 0, 100, 100]),
            // No process known.
            window(5, 0, [0, 0, 10, 10]),
        ];
        assert_eq!(pids_to_ask(&windows, left, None), [20, 30]);
        let right = Rect::new(1280, 0, 1024, 768);
        assert_eq!(pids_to_ask(&windows, right, None), [20, 40]);
    }

    #[test]
    fn a_window_screenshot_asks_only_the_process_of_the_window() {
        let monitor = Rect::new(0, 0, 1280, 800);
        let windows = [
            window(1, 30, [10, 10, 200, 100]),
            window(3, 20, [100, 100, 200, 200]),
        ];
        assert_eq!(pids_to_ask(&windows, monitor, Some(3)), [20]);
        assert_eq!(pids_to_ask(&windows, monitor, Some(99)), Vec::<i32>::new());
    }
}
