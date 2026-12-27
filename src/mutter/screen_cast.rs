//! `org.gnome.Mutter.ScreenCast`: one stream per monitor. Input needs the stream path;
//! capture needs the PipeWire node.

use std::collections::HashMap;

use zbus::proxy;
use zbus::{OwnedObjectPath, OwnedVariant, Variant};

#[proxy(
    interface = "org.gnome.Mutter.ScreenCast",
    default_service = "org.gnome.Mutter.ScreenCast",
    default_path = "/org/gnome/Mutter/ScreenCast"
)]
pub trait ScreenCast {
    fn create_session(
        &self,
        properties: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "org.gnome.Mutter.ScreenCast.Session",
    default_service = "org.gnome.Mutter.ScreenCast"
)]
pub trait ScreenCastSession {
    fn record_monitor(
        &self,
        connector: &str,
        properties: HashMap<&str, Variant<'_>>,
    ) -> zbus::Result<OwnedObjectPath>;

    /// Only for a session that is not linked to a remote desktop session; a linked one
    /// is started by the remote desktop session.
    fn start(&self) -> zbus::Result<()>;
    fn stop(&self) -> zbus::Result<()>;
}

#[proxy(
    interface = "org.gnome.Mutter.ScreenCast.Stream",
    default_service = "org.gnome.Mutter.ScreenCast"
)]
pub trait ScreenCastStream {
    #[zbus(signal)]
    fn pipe_wire_stream_added(&self, node_id: u32) -> zbus::Result<()>;

    /// `position` and `size` of the source in the compositor coordinate space, and for a
    /// monitor stream its `output-name`. Set when the stream is created.
    #[zbus(property)]
    fn parameters(&self) -> zbus::Result<HashMap<String, OwnedVariant>>;
}

/// The layout rectangle of a stream, from its `Parameters`: position and size, in the
/// coordinates of the desktop.
pub fn layout_of(parameters: &HashMap<String, OwnedVariant>) -> Option<((i32, i32), (i32, i32))> {
    let pair = |key: &str| -> Option<(i32, i32)> {
        <(i32, i32)>::try_from(parameters.get(key)?.try_clone().ok()?).ok()
    };
    Some((pair("position")?, pair("size")?))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params(
        position: Option<(i32, i32)>,
        size: Option<(i32, i32)>,
    ) -> HashMap<String, OwnedVariant> {
        let mut map = HashMap::new();
        if let Some(p) = position {
            map.insert("position".to_owned(), Variant::from(p).try_into().unwrap());
        }
        if let Some(s) = size {
            map.insert("size".to_owned(), Variant::from(s).try_into().unwrap());
        }
        map.insert(
            "output-name".to_owned(),
            Variant::from("DP-1").try_into().unwrap(),
        );
        map
    }

    #[test]
    fn the_layout_is_position_and_size() {
        let p = params(Some((-1920, 120)), Some((1920, 1080)));
        assert_eq!(layout_of(&p), Some(((-1920, 120), (1920, 1080))));
    }

    #[test]
    fn a_missing_or_wrong_part_gives_no_layout() {
        assert_eq!(layout_of(&params(None, Some((1, 1)))), None);
        assert_eq!(layout_of(&params(Some((0, 0)), None)), None);
        let mut p = params(Some((0, 0)), Some((1, 1)));
        p.insert("size".into(), Variant::from("big").try_into().unwrap());
        assert_eq!(layout_of(&p), None);
    }
}
