//! Everything that talks to Mutter. Keeping it in one place means a GNOME upgrade
//! only has to be fixed here. It works on any connection: the private bus of an
//! isolated desktop, or the user's own session bus.

pub mod display_config;
pub mod remote_desktop;
pub mod screen_cast;

use std::collections::HashMap;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use zbus::Connection;
use zbus::{OwnedFd, OwnedObjectPath, Variant};

use crate::error::{CALL_TIMEOUT, Error, Result, within};
pub use display_config::Monitor;
use display_config::{DisplayConfigProxy, MonitorsChangedStream};
use remote_desktop::{RemoteDesktopProxy, RemoteDesktopSessionProxy};
use screen_cast::{ScreenCastProxy, ScreenCastSessionProxy, ScreenCastStreamProxy};

const REMOTE_DESKTOP_NAME: &str = "org.gnome.Mutter.RemoteDesktop";
/// Embedded cursor in the stream, so screenshots show the pointer.
const CURSOR_MODE_EMBEDDED: u32 = 1;
const STREAM_TIMEOUT: Duration = Duration::from_secs(15);

/// A monitor together with the stream Mutter records for it.
#[derive(Debug, Clone)]
pub struct MonitorStream {
    pub monitor: Monitor,
    /// D-Bus path of the stream; absolute pointer motion is addressed to it.
    pub stream_path: String,
    /// PipeWire node that carries its frames.
    pub node_id: u32,
}

/// A remote desktop session with one linked screen cast stream per monitor.
pub struct MutterSession {
    rd: RemoteDesktopSessionProxy<'static>,
    streams: Vec<MonitorStream>,
    closed: watch::Receiver<bool>,
    watcher: JoinHandle<()>,
    /// Why the monitors are no longer those of the streams, once that is so.
    layout: watch::Receiver<Option<String>>,
    layout_watcher: JoinHandle<()>,
}

/// Whether the message of a failed `CreateSession` says that GNOME has switched remote
/// access off. GNOME Shell does that while the lock screen or the login screen is up
/// (`inhibit_remote_access`, see `js/ui/main.js`); Mutter then refuses with "Session
/// creation inhibited".
pub fn is_inhibited(message: &str) -> bool {
    message.contains("Session creation inhibited")
}

/// True for the error that Mutter gives for a stream that no longer exists.
fn is_unknown_stream(message: &str) -> bool {
    message.contains("Unknown stream")
}

/// Makes the refusal of a session a `desktop_locked` error, and leaves other errors alone.
fn refused(e: Error) -> Error {
    if is_inhibited(&e.to_string()) {
        Error::DesktopLocked
    } else {
        e
    }
}

impl MutterSession {
    /// Creates and starts a session, in the order Mutter requires: the screen cast
    /// session is linked to the remote desktop session, and only the remote desktop
    /// session is started.
    pub async fn new(conn: &Connection) -> Result<Self> {
        // Listening comes first: a change between reading the monitors and listening would
        // be missed.
        let changes = DisplayConfigProxy::new(conn)
            .await?
            .receive_monitors_changed()
            .await?;
        let monitors = display_config::current_monitors(conn).await?;
        let opened = monitors.clone();

        let rd_path = within(
            "RemoteDesktop.CreateSession",
            CALL_TIMEOUT,
            RemoteDesktopProxy::new(conn).await?.create_session(),
        )
        .await
        .map_err(refused)?;
        let rd = session_proxy(conn, rd_path).await?;
        let session_id = within("SessionId", CALL_TIMEOUT, rd.session_id()).await?;

        let mut options = HashMap::new();
        options.insert("remote-desktop-session-id", Variant::from(session_id));
        let sc_path = within(
            "ScreenCast.CreateSession",
            CALL_TIMEOUT,
            ScreenCastProxy::new(conn).await?.create_session(options),
        )
        .await
        .map_err(refused)?;
        let sc = ScreenCastSessionProxy::builder(conn)
            .path(sc_path)
            .build()
            .await?;

        // The signals must be subscribed before Start, or a fast stream is missed.
        let closed = spawn_watcher(conn, &rd).await?;
        let mut pending = Vec::new();
        for monitor in monitors {
            let mut options = HashMap::new();
            options.insert("cursor-mode", Variant::from(CURSOR_MODE_EMBEDDED));
            let path = within(
                "RecordMonitor",
                CALL_TIMEOUT,
                sc.record_monitor(&monitor.connector, options),
            )
            .await?;
            let stream = ScreenCastStreamProxy::builder(conn)
                .path(path.clone())
                .build()
                .await?;
            let added = stream.receive_pipe_wire_stream_added().await?;
            // The rectangle that the stream is mapped to is the one to aim at. A size
            // worked out from the mode can be off by the rounding rules of Mutter.
            let monitor = match within("Stream.Parameters", CALL_TIMEOUT, stream.parameters()).await
            {
                Ok(parameters) => match screen_cast::layout_of(&parameters) {
                    Some((position, size)) => monitor.with_layout(position, size),
                    None => monitor,
                },
                Err(_) => monitor,
            };
            pending.push((monitor, path, added));
        }

        // GNOME can end the session while we set it up: the user pressed stop, or locked the
        // screen. Calls then fail in several ways, or never answer. The end wins.
        let ended = || *closed.0.borrow();
        within("RemoteDesktop.Start", CALL_TIMEOUT, rd.start())
            .await
            .map_err(refused)
            .map_err(|e| if ended() { Error::SessionEnded } else { e })?;

        let mut streams = Vec::new();
        for (monitor, path, mut added) in pending {
            let mut gone = closed.0.clone();
            let waited = within("PipeWireStreamAdded", STREAM_TIMEOUT, async {
                tokio::select! {
                    signal = added.next() => signal.ok_or(Error::DesktopClosed),
                    _ = gone.wait_for(|c| *c) => Err(Error::SessionEnded),
                }
            })
            .await;
            let signal = waited.map_err(|e| if ended() { Error::SessionEnded } else { e })?;
            streams.push(MonitorStream {
                monitor,
                stream_path: path.to_string(),
                node_id: signal.args()?.node_id,
            });
        }
        let (layout, layout_watcher) = spawn_layout_watcher(conn.clone(), changes, opened);
        Ok(Self {
            rd,
            streams,
            closed: closed.0,
            watcher: closed.1,
            layout,
            layout_watcher,
        })
    }

    pub fn monitors(&self) -> &[MonitorStream] {
        &self.streams
    }

    /// Why the streams no longer match the monitors, or `None` while they do. A monitor
    /// that was plugged in or out, or got another scale, position or size, ends up here.
    pub fn layout_change(&self) -> Option<String> {
        self.layout.borrow().clone()
    }

    /// A receiver for [`Self::layout_change`], for the capture side.
    pub fn layout(&self) -> watch::Receiver<Option<String>> {
        self.layout.clone()
    }

    /// Fails with `monitors_changed` once the monitors differ from those of the streams.
    /// Aiming with the old layout would put the pointer in the wrong place.
    pub fn ensure_layout(&self) -> Result<()> {
        match self.layout_change() {
            Some(reason) => Err(Error::MonitorsChanged(reason)),
            None => Ok(()),
        }
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Resolves when Mutter ends the session, for example because the Shell died or the
    /// user stopped sharing.
    pub async fn wait_closed(&self) {
        let mut closed = self.closed.clone();
        let _ = closed.wait_for(|c| *c).await;
    }

    /// The raw proxy, for the clipboard. Callers must use [`within`] for each call.
    pub(crate) fn remote_desktop(&self) -> Result<&RemoteDesktopSessionProxy<'static>> {
        self.ensure_open()?;
        Ok(&self.rd)
    }

    fn ensure_open(&self) -> Result<()> {
        if self.is_closed() {
            Err(Error::DesktopClosed)
        } else {
            Ok(())
        }
    }

    pub async fn key_keysym(&self, keysym: u32, down: bool) -> Result<()> {
        self.ensure_open()?;
        within(
            "NotifyKeyboardKeysym",
            CALL_TIMEOUT,
            self.rd.notify_keyboard_keysym(keysym, down),
        )
        .await
    }

    /// `evdev` is a Linux input event code such as `KEY_V` (47).
    pub async fn key_evdev(&self, evdev: u32, down: bool) -> Result<()> {
        self.ensure_open()?;
        within(
            "NotifyKeyboardKeycode",
            CALL_TIMEOUT,
            self.rd.notify_keyboard_keycode(evdev, down),
        )
        .await
    }

    pub async fn button(&self, evdev_button: i32, down: bool) -> Result<()> {
        self.ensure_open()?;
        within(
            "NotifyPointerButton",
            CALL_TIMEOUT,
            self.rd.notify_pointer_button(evdev_button, down),
        )
        .await
    }

    /// `x` and `y` are in the pixels of the monitor's stream.
    pub async fn motion_absolute(&self, stream: &MonitorStream, x: f64, y: f64) -> Result<()> {
        self.ensure_open()?;
        self.ensure_layout()?;
        let sent = within(
            "NotifyPointerMotionAbsolute",
            CALL_TIMEOUT,
            self.rd
                .notify_pointer_motion_absolute(&stream.stream_path, x, y),
        )
        .await;
        match sent {
            Err(e) if is_unknown_stream(&e.to_string()) => Err(self.stream_gone(e).await),
            other => other,
        }
    }

    /// Mutter drops the streams of a monitor that changed a moment before our own watcher
    /// sees the change. A call in that gap fails with "Unknown stream". Wait a short time
    /// for the watcher, so that the error names the real cause.
    async fn stream_gone(&self, error: Error) -> Error {
        let mut layout = self.layout.clone();
        let changed = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            layout.wait_for(Option::is_some),
        )
        .await;
        match self.layout_change() {
            Some(reason) if changed.is_ok() => Error::MonitorsChanged(reason),
            _ => error,
        }
    }

    /// Axis 0 is vertical, 1 is horizontal; positive steps scroll down or right.
    pub async fn axis_discrete(&self, axis: u32, steps: i32) -> Result<()> {
        self.ensure_open()?;
        within(
            "NotifyPointerAxisDiscrete",
            CALL_TIMEOUT,
            self.rd.notify_pointer_axis_discrete(axis, steps),
        )
        .await
    }

    pub async fn axis_smooth(&self, dx: f64, dy: f64, flags: u32) -> Result<()> {
        self.ensure_open()?;
        within(
            "NotifyPointerAxis",
            CALL_TIMEOUT,
            self.rd.notify_pointer_axis(dx, dy, flags),
        )
        .await
    }

    pub(crate) async fn read_fd(&self, mime_type: &str) -> Result<OwnedFd> {
        within(
            "SelectionRead",
            CALL_TIMEOUT,
            self.remote_desktop()?.selection_read(mime_type),
        )
        .await
    }

    /// A receiver that turns `true` when the session ends.
    pub fn closed(&self) -> watch::Receiver<bool> {
        self.closed.clone()
    }

    /// Ends the session. A session that is merely dropped ends when its connection does.
    pub async fn close(&self) {
        if !self.is_closed() {
            let _ = within("RemoteDesktop.Stop", CALL_TIMEOUT, self.rd.stop()).await;
        }
    }
}

impl Drop for MutterSession {
    fn drop(&mut self) {
        self.watcher.abort();
        self.layout_watcher.abort();
    }
}

/// One monitor's screen cast in a session of its own, not linked to the remote desktop
/// session. Recording uses it so that a slow encoder cannot stall the frames screenshots
/// read.
pub struct CastSession {
    session: ScreenCastSessionProxy<'static>,
    /// PipeWire node that carries the frames.
    pub node_id: u32,
}

impl CastSession {
    pub async fn start(conn: &Connection, connector: &str) -> Result<Self> {
        let path = within(
            "ScreenCast.CreateSession",
            CALL_TIMEOUT,
            ScreenCastProxy::new(conn)
                .await?
                .create_session(HashMap::new()),
        )
        .await?;
        let session = ScreenCastSessionProxy::builder(conn)
            .path(path)
            .build()
            .await?;
        let mut options = HashMap::new();
        options.insert("cursor-mode", Variant::from(CURSOR_MODE_EMBEDDED));
        let stream_path = within(
            "RecordMonitor",
            CALL_TIMEOUT,
            session.record_monitor(connector, options),
        )
        .await?;
        let stream = ScreenCastStreamProxy::builder(conn)
            .path(stream_path)
            .build()
            .await?;
        let mut added = stream.receive_pipe_wire_stream_added().await?;
        let started = within("ScreenCast.Start", CALL_TIMEOUT, session.start()).await;
        let node = match started {
            Ok(()) => {
                within("PipeWireStreamAdded", STREAM_TIMEOUT, async {
                    added.next().await.ok_or(Error::DesktopClosed)
                })
                .await
            }
            Err(e) => Err(e),
        };
        match node.and_then(|signal| Ok(signal.args()?.node_id)) {
            Ok(node_id) => Ok(Self { session, node_id }),
            Err(e) => {
                let _ = within("ScreenCast.Stop", CALL_TIMEOUT, session.stop()).await;
                Err(e)
            }
        }
    }

    /// Ends the cast. Fails quietly when the Shell is already gone.
    pub async fn stop(&self) {
        let _ = within("ScreenCast.Stop", CALL_TIMEOUT, self.session.stop()).await;
    }
}

/// Starts a task that notes why the monitors differ from `opened`, as soon as they do.
/// `MonitorsChanged` also comes for changes that leave the layout as it is, so every
/// signal is followed by a look at the monitors, and only a difference counts.
fn spawn_layout_watcher(
    conn: Connection,
    mut changes: MonitorsChangedStream,
    opened: Vec<Monitor>,
) -> (watch::Receiver<Option<String>>, JoinHandle<()>) {
    let (tx, rx) = watch::channel(None);
    let task = tokio::spawn(async move {
        while changes.next().await.is_some() {
            let now = display_config::current_monitors(&conn).await;
            let now = now.as_deref().map_err(ToString::to_string);
            if let Some(reason) = display_config::describe_change(&opened, now) {
                let _ = tx.send(Some(reason));
                return;
            }
        }
    });
    (rx, task)
}

async fn session_proxy(
    conn: &Connection,
    path: OwnedObjectPath,
) -> Result<RemoteDesktopSessionProxy<'static>> {
    Ok(RemoteDesktopSessionProxy::builder(conn)
        .path(path)
        .build()
        .await?)
}

/// Starts a task that flips the returned receiver to `true` when the session ends: Mutter
/// sends `Closed`, or the process that owns the service vanishes from the bus.
async fn spawn_watcher(
    conn: &Connection,
    rd: &RemoteDesktopSessionProxy<'static>,
) -> Result<(watch::Receiver<bool>, JoinHandle<()>)> {
    let mut closed = rd.receive_closed().await?;
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let mut owner = dbus
        .receive_name_owner_changed_with_args(&[(0, REMOTE_DESKTOP_NAME)])
        .await?;
    let (tx, rx) = watch::channel(false);
    let task = tokio::spawn(async move {
        // A stream that ends means the connection is gone, which is also a close.
        tokio::select! {
            _ = closed.next() => {}
            _ = async {
                while let Some(change) = owner.next().await {
                    if change.args().is_ok_and(|a| a.new_owner().is_none()) {
                        break;
                    }
                }
            } => {}
        }
        let _ = tx.send(true);
    });
    Ok((rx, task))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refused_session_is_a_locked_desktop() {
        let e = refused(Error::StartupFailed(
            "CreateSession: Session creation inhibited".into(),
        ));
        assert_eq!(e.code(), "desktop_locked");
        assert!(is_inhibited(
            "org.freedesktop.DBus.Error.Failed: Session creation inhibited"
        ));
    }

    #[test]
    fn an_unknown_stream_is_recognised() {
        assert!(is_unknown_stream(
            "D-Bus: org.freedesktop.DBus.Error.Failed: Unknown stream"
        ));
        assert!(!is_unknown_stream("Unknown session"));
    }

    #[test]
    fn other_errors_are_left_alone() {
        let e = refused(Error::StartupFailed("no such object".into()));
        assert_eq!(e.code(), "startup_failed");
        assert!(!is_inhibited("something else"));
    }
}
