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
}

impl MutterSession {
    /// Creates and starts a session, in the order Mutter requires: the screen cast
    /// session is linked to the remote desktop session, and only the remote desktop
    /// session is started.
    pub async fn new(conn: &Connection) -> Result<Self> {
        let monitors = display_config::current_monitors(conn).await?;

        let rd_path = within(
            "RemoteDesktop.CreateSession",
            CALL_TIMEOUT,
            RemoteDesktopProxy::new(conn).await?.create_session(),
        )
        .await?;
        let rd = session_proxy(conn, rd_path).await?;
        let session_id = within("SessionId", CALL_TIMEOUT, rd.session_id()).await?;

        let mut options = HashMap::new();
        options.insert("remote-desktop-session-id", Variant::from(session_id));
        let sc_path = within(
            "ScreenCast.CreateSession",
            CALL_TIMEOUT,
            ScreenCastProxy::new(conn).await?.create_session(options),
        )
        .await?;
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
            pending.push((monitor, path, added));
        }

        within("RemoteDesktop.Start", CALL_TIMEOUT, rd.start()).await?;

        let mut streams = Vec::new();
        for (monitor, path, mut added) in pending {
            let signal = within("PipeWireStreamAdded", STREAM_TIMEOUT, async {
                added.next().await.ok_or(Error::DesktopClosed)
            })
            .await?;
            streams.push(MonitorStream {
                monitor,
                stream_path: path.to_string(),
                node_id: signal.args()?.node_id,
            });
        }
        Ok(Self {
            rd,
            streams,
            closed: closed.0,
            watcher: closed.1,
        })
    }

    pub fn monitors(&self) -> &[MonitorStream] {
        &self.streams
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
        within(
            "NotifyPointerMotionAbsolute",
            CALL_TIMEOUT,
            self.rd
                .notify_pointer_motion_absolute(&stream.stream_path, x, y),
        )
        .await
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
