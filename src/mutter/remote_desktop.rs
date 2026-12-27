//! `org.gnome.Mutter.RemoteDesktop`: input injection and the clipboard.
//! Only the methods this crate uses are declared. Never add `SetKeymap`: it crashes the Shell.

use std::collections::HashMap;

use zbus::proxy;
use zbus::{OwnedFd, OwnedObjectPath, OwnedVariant, Variant};

#[proxy(
    interface = "org.gnome.Mutter.RemoteDesktop",
    default_service = "org.gnome.Mutter.RemoteDesktop",
    default_path = "/org/gnome/Mutter/RemoteDesktop"
)]
pub trait RemoteDesktop {
    fn create_session(&self) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "org.gnome.Mutter.RemoteDesktop.Session",
    default_service = "org.gnome.Mutter.RemoteDesktop"
)]
pub trait RemoteDesktopSession {
    fn start(&self) -> zbus::Result<()>;
    fn stop(&self) -> zbus::Result<()>;

    fn notify_keyboard_keycode(&self, keycode: u32, state: bool) -> zbus::Result<()>;
    fn notify_keyboard_keysym(&self, keysym: u32, state: bool) -> zbus::Result<()>;
    fn notify_pointer_button(&self, button: i32, state: bool) -> zbus::Result<()>;
    fn notify_pointer_axis(&self, dx: f64, dy: f64, flags: u32) -> zbus::Result<()>;
    fn notify_pointer_axis_discrete(&self, axis: u32, steps: i32) -> zbus::Result<()>;
    fn notify_pointer_motion_absolute(&self, stream: &str, x: f64, y: f64) -> zbus::Result<()>;

    fn enable_clipboard(&self, options: HashMap<&str, Variant<'_>>) -> zbus::Result<()>;
    fn set_selection(&self, options: HashMap<&str, Variant<'_>>) -> zbus::Result<()>;
    fn selection_read(&self, mime_type: &str) -> zbus::Result<OwnedFd>;
    fn selection_write(&self, serial: u32) -> zbus::Result<OwnedFd>;
    fn selection_write_done(&self, serial: u32, success: bool) -> zbus::Result<()>;

    #[zbus(signal)]
    fn closed(&self) -> zbus::Result<()>;
    #[zbus(signal)]
    fn selection_owner_changed(&self, options: HashMap<String, OwnedVariant>) -> zbus::Result<()>;
    #[zbus(signal)]
    fn selection_transfer(&self, mime_type: String, serial: u32) -> zbus::Result<()>;

    #[zbus(property)]
    fn session_id(&self) -> zbus::Result<String>;
}
