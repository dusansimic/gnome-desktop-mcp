//! Screenshots and screen recordings of a desktop.
//!
//! Every monitor has a [`Stream`] that keeps its newest frame, so a screenshot is a read
//! of memory (plus a short wait for the screen to settle). Recordings run in screen cast
//! sessions of their own, see [`record`].

pub mod record;
pub mod screenshot;
pub mod stream;

use std::sync::{Arc, Mutex};

use tokio::sync::watch;
use zbus::Connection;

use crate::error::{Error, Result};
use crate::mutter::{Monitor, MutterSession};
use record::{Recorder, RecordingInfo};
use screenshot::Shots;
pub use stream::Stream;

/// Initialises GStreamer once; later calls are free.
pub(crate) fn init() -> Result<()> {
    gstreamer::init().map_err(|e| Error::Capture(format!("cannot initialise GStreamer: {e}")))
}

/// A rectangle in logical desktop pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    fn right(&self) -> i32 {
        self.x + self.width
    }

    fn bottom(&self) -> i32 {
        self.y + self.height
    }

    pub fn is_empty(&self) -> bool {
        self.width <= 0 || self.height <= 0
    }

    /// Whether `other` lies completely inside this rectangle.
    pub fn contains_rect(&self, other: &Rect) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.right() <= self.right()
            && other.bottom() <= self.bottom()
    }

    /// The part both rectangles cover, if any.
    pub fn intersect(&self, other: &Rect) -> Option<Rect> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        (right > x && bottom > y).then(|| Rect::new(x, y, right - x, bottom - y))
    }
}

impl From<[i32; 4]> for Rect {
    fn from([x, y, width, height]: [i32; 4]) -> Self {
        Self::new(x, y, width, height)
    }
}

impl From<&Monitor> for Rect {
    fn from(m: &Monitor) -> Self {
        Self::new(m.x, m.y, m.width, m.height)
    }
}

/// The capture side of a desktop: one stream per monitor, the screenshots taken so far
/// and the running recordings.
pub struct Capture {
    monitors: Vec<Monitor>,
    streams: Vec<Stream>,
    closed: watch::Receiver<bool>,
    /// Why the monitors no longer match the streams, see [`MutterSession::layout_change`].
    layout: watch::Receiver<Option<String>>,
    shots: Mutex<Shots>,
    recorder: Arc<Recorder>,
}

impl Capture {
    /// Starts a stream per monitor of `session` and waits for every first frame.
    pub async fn start(conn: &Connection, session: &MutterSession) -> Result<Self> {
        let monitors: Vec<Monitor> = session
            .monitors()
            .iter()
            .map(|s| s.monitor.clone())
            .collect();
        let streams = session
            .monitors()
            .iter()
            .map(|s| Stream::start(s.node_id))
            .collect::<Result<Vec<_>>>()?;
        for stream in &streams {
            stream.wait_first_frame().await?;
        }
        Ok(Self {
            recorder: Arc::new(Recorder::new(
                conn.clone(),
                monitors.clone(),
                session.closed(),
                session.layout(),
            )),
            monitors,
            streams,
            closed: session.closed(),
            layout: session.layout(),
            shots: Mutex::new(Shots::default()),
        })
    }

    /// Fails when the desktop ended, or when its monitors are not those of the streams any
    /// more: a frame of the old layout would show the wrong place.
    fn ensure_open(&self) -> Result<()> {
        if *self.closed.borrow() {
            return Err(Error::DesktopClosed);
        }
        match self.layout.borrow().clone() {
            Some(reason) => Err(Error::MonitorsChanged(reason)),
            None => Ok(()),
        }
    }

    /// Finishes the recordings that are still running, then stops the streams. Returns the
    /// recordings nobody collected, with their files.
    pub async fn close(self) -> Vec<RecordingInfo> {
        let recordings = self.recorder.finish_all().await;
        // Stopping a pipeline waits for its threads.
        let _ = tokio::task::spawn_blocking(move || drop(self.streams)).await;
        recordings
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rectangles_intersect_and_contain() {
        let screen = Rect::new(0, 0, 100, 50);
        assert!(screen.contains_rect(&Rect::new(10, 10, 90, 40)));
        assert!(!screen.contains_rect(&Rect::new(10, 10, 91, 40)));
        assert_eq!(
            screen.intersect(&Rect::new(-20, 30, 50, 50)),
            Some(Rect::new(0, 30, 30, 20))
        );
        assert_eq!(screen.intersect(&Rect::new(100, 0, 5, 5)), None);
        assert!(Rect::new(0, 0, 0, 5).is_empty());
    }
}
