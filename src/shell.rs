//! Client for the helper extension that runs inside GNOME Shell (see `extension/`).

use serde::Deserialize;
use zbus::{Connection, proxy};

use crate::error::{CALL_TIMEOUT, Error, Result, within};

pub const EXTENSION_UUID: &str = "gnome-desktop-mcp@dusansimic.dev";
pub const BUS_NAME: &str = "dev.dusansimic.GnomeDesktopMcp";
pub const EXTENSION_JS: &str = include_str!("../extension/extension.js");
pub const EXTENSION_METADATA: &str = include_str!("../extension/metadata.json");

#[proxy(
    interface = "dev.dusansimic.GnomeDesktopMcp",
    default_service = "dev.dusansimic.GnomeDesktopMcp",
    default_path = "/dev/dusansimic/GnomeDesktopMcp"
)]
trait Helper {
    fn get_pointer(&self) -> zbus::Result<(i32, i32, u32)>;
    fn list_windows(&self) -> zbus::Result<String>;
    fn activate_window(&self, id: u64) -> zbus::Result<bool>;
    fn hide_overview(&self) -> zbus::Result<bool>;
    fn wait_frame(&self) -> zbus::Result<bool>;
    fn get_input_source(&self) -> zbus::Result<String>;
}

/// The lock screen, as GNOME Shell itself exports it. The well-known name
/// `org.gnome.ScreenSaver` belongs to a separate service that D-Bus may have to start; the
/// Shell's own name is always there, and asking it starts nothing.
#[proxy(
    interface = "org.gnome.ScreenSaver",
    default_service = "org.gnome.Shell.ScreenShield",
    default_path = "/org/gnome/ScreenSaver"
)]
trait ScreenShield {
    fn get_active(&self) -> zbus::Result<bool>;
}

/// The switch for toolkit accessibility, which is what the desktop setting
/// "Always show accessibility menu" and screen readers turn on.
#[proxy(
    interface = "org.a11y.Status",
    default_service = "org.a11y.Bus",
    default_path = "/org/a11y/bus"
)]
trait A11yStatus {
    #[zbus(property)]
    fn is_enabled(&self) -> zbus::Result<bool>;
}

#[proxy(
    interface = "org.gnome.Shell",
    default_service = "org.gnome.Shell",
    default_path = "/org/gnome/Shell"
)]
trait GnomeShell {
    #[zbus(property)]
    fn overview_active(&self) -> zbus::Result<bool>;
}

/// Whether the lock screen is up. This is the state in which GNOME Shell switches remote
/// access off (`inhibit_remote_access`); it only reads, and never locks or unlocks.
/// There is a short time (about 0.3 s, while the lock screen fades in) in which the Shell
/// has switched remote access off but still answers false.
///
/// A Shell without a lock screen (it has none when logind cannot lock the session, as in
/// containers) does not own the name. It cannot be locked, so the answer is `false`.
pub async fn screen_locked(conn: &Connection) -> Result<bool> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let name =
        zbus::names::BusName::try_from("org.gnome.Shell.ScreenShield").expect("valid bus name");
    if !within("NameHasOwner", CALL_TIMEOUT, dbus.name_has_owner(name)).await? {
        return Ok(false);
    }
    let proxy = ScreenShieldProxy::new(conn).await.map_err(failed)?;
    within("ScreenShield.GetActive", CALL_TIMEOUT, async {
        proxy.get_active().await.map_err(failed)
    })
    .await
}

/// Whether the overview is showing. Read fresh each time.
pub async fn overview_active(conn: &Connection) -> Result<bool> {
    let proxy = GnomeShellProxy::builder(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(failed)?;
    within("OverviewActive", CALL_TIMEOUT, async {
        proxy.overview_active().await.map_err(failed)
    })
    .await
}

/// Whether applications of this session offer their accessibility tree. Only reads: the
/// switch is never turned on from here. A session without the accessibility bus counts as off.
pub async fn accessibility_enabled(conn: &Connection) -> Result<bool> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let name = zbus::names::BusName::try_from("org.a11y.Bus").expect("valid bus name");
    if !within("NameHasOwner", CALL_TIMEOUT, dbus.name_has_owner(name)).await? {
        return Ok(false);
    }
    let proxy = A11yStatusProxy::builder(conn)
        .cache_properties(zbus::proxy::CacheProperties::No)
        .build()
        .await
        .map_err(failed)?;
    within("org.a11y.Status.IsEnabled", CALL_TIMEOUT, async {
        proxy.is_enabled().await.map_err(failed)
    })
    .await
}

/// Whether the helper extension is on the bus: loaded, enabled and running.
pub async fn extension_running(conn: &Connection) -> Result<bool> {
    let dbus = zbus::fdo::DBusProxy::new(conn).await?;
    let name = zbus::names::BusName::try_from(BUS_NAME).expect("valid bus name");
    within("NameHasOwner", CALL_TIMEOUT, dbus.name_has_owner(name)).await
}

/// A window as the Shell sees it. Rectangles are `[x, y, width, height]` in logical pixels.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Window {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub pid: i32,
    pub focused: bool,
    pub monitor: i32,
    pub frame: [i32; 4],
    /// Includes client-side shadows; widget positions reported by GTK are relative to this.
    pub buffer: [i32; 4],
}

impl Window {
    /// Whether a logical pixel is inside the window's frame.
    pub fn contains(&self, x: i32, y: i32) -> bool {
        let [fx, fy, w, h] = self.frame;
        x >= fx && y >= fy && x < fx + w && y < fy + h
    }
}

/// The window on top at a pixel. The Shell lists windows from bottom to top.
pub fn window_at(windows: &[Window], x: i32, y: i32) -> Option<&Window> {
    windows.iter().rev().find(|w| w.contains(x, y))
}

#[derive(Clone)]
pub struct ShellClient {
    proxy: HelperProxy<'static>,
}

fn failed(e: zbus::Error) -> Error {
    Error::Extension(e.to_string())
}

impl ShellClient {
    pub async fn new(conn: &Connection) -> Result<Self> {
        let proxy = HelperProxy::new(conn).await.map_err(failed)?;
        Ok(Self { proxy })
    }

    /// The pointer position in logical pixels.
    pub async fn pointer(&self) -> Result<(i32, i32)> {
        let (x, y, _mods) = self.call("GetPointer", self.proxy.get_pointer()).await?;
        Ok((x, y))
    }

    pub async fn windows(&self) -> Result<Vec<Window>> {
        let json = self.call("ListWindows", self.proxy.list_windows()).await?;
        serde_json::from_str(&json).map_err(|e| Error::Extension(format!("ListWindows: {e}")))
    }

    /// Returns false when no window has this id.
    pub async fn activate_window(&self, id: u64) -> Result<bool> {
        self.call("ActivateWindow", self.proxy.activate_window(id))
            .await
    }

    pub async fn hide_overview(&self) -> Result<()> {
        self.call("HideOverview", self.proxy.hide_overview())
            .await
            .map(drop)
    }

    /// Waits until the Shell has painted a frame; false if none was painted in time.
    pub async fn wait_frame(&self) -> Result<bool> {
        self.call("WaitFrame", self.proxy.wait_frame()).await
    }

    /// The XKB id of the active keyboard layout, such as `us` or `rs+latin`.
    pub async fn input_source(&self) -> Result<String> {
        self.call("GetInputSource", self.proxy.get_input_source())
            .await
    }

    async fn call<T>(&self, what: &str, call: impl Future<Output = zbus::Result<T>>) -> Result<T> {
        within(what, CALL_TIMEOUT, async { call.await.map_err(failed) }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_matches_the_constants() {
        let meta: serde_json::Value = serde_json::from_str(EXTENSION_METADATA).unwrap();
        assert_eq!(meta["uuid"], EXTENSION_UUID);
        assert_eq!(meta["shell-version"], serde_json::json!(["50"]));
        assert!(
            meta["description"]
                .as_str()
                .unwrap()
                .contains("Not affiliated with The GNOME Project or the GNOME Foundation.")
        );
    }

    #[test]
    fn extension_stays_small_and_has_no_eval() {
        assert!(EXTENSION_JS.lines().count() < 150);
        assert!(!EXTENSION_JS.contains("eval"));
        assert!(EXTENSION_JS.contains(BUS_NAME));
    }

    fn window(id: u64, frame: [i32; 4]) -> Window {
        Window {
            id,
            title: String::new(),
            app_id: String::new(),
            pid: 1,
            focused: false,
            monitor: 0,
            frame,
            buffer: frame,
        }
    }

    #[test]
    fn the_topmost_window_under_a_pixel_is_the_last_one_listed() {
        let windows = [window(1, [0, 0, 100, 100]), window(2, [50, 50, 100, 100])];
        assert_eq!(window_at(&windows, 10, 10).map(|w| w.id), Some(1));
        assert_eq!(window_at(&windows, 60, 60).map(|w| w.id), Some(2));
        assert_eq!(window_at(&windows, 149, 149).map(|w| w.id), Some(2));
        // The frame ends before its right and bottom edge pixel.
        assert!(window_at(&windows, 150, 150).is_none());
        assert!(window_at(&windows, 100, 10).is_none());
        assert!(window_at(&windows, -1, 5).is_none());
        assert!(window_at(&[], 0, 0).is_none());
    }

    #[test]
    fn window_list_parses() {
        let json = r#"[{"id":7,"title":"T","app_id":"a","pid":3,"focused":true,"monitor":0,
            "frame":[1,2,3,4],"buffer":[0,1,5,6]}]"#;
        let windows: Vec<Window> = serde_json::from_str(json).unwrap();
        assert_eq!(windows[0].frame, [1, 2, 3, 4]);
        assert_eq!(windows[0].buffer, [0, 1, 5, 6]);
    }
}
