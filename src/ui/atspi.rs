//! The few AT-SPI interfaces this crate speaks, as small zbus proxies on the desktop's
//! private accessibility bus.
//!
//! The `atspi` crate (0.30) is built on zbus 5, and this crate uses zbus 6; two majors of
//! the D-Bus stack in one binary would double the work of building it. What we need is five
//! interfaces and a dozen calls, so they are written here.
//!
//! Proxies are built per call without property caching: that costs no message, and no
//! match rule that the bus would have to remember.

use std::collections::HashMap;

use zbus::fdo::DBusProxy;
use zbus::names::BusName;
use zbus::{Connection, OwnedObjectPath, proxy};

use super::roles::{Role, States};
use super::tree::{Accessibles, Caps, Fail, Text};
use crate::capture::Rect;
use crate::error::{CALL_TIMEOUT, Error, Result, within};

const REGISTRY: &str = "org.a11y.atspi.Registry";
const REGISTRY_ROOT: &str = "/org/a11y/atspi/accessible/root";
/// What AT-SPI sends for "no object": the parent of an application, for example.
const NULL_PATH: &str = "/org/a11y/atspi/null";

const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
/// `AtspiCoordType`: relative to the top-level window.
const COORD_WINDOW: u32 = 1;

#[proxy(interface = "org.a11y.Bus")]
trait A11yBus {
    fn get_address(&self) -> zbus::Result<String>;
}

#[proxy(interface = "org.a11y.atspi.Accessible")]
trait Accessible {
    fn get_children(&self) -> zbus::Result<Vec<(String, OwnedObjectPath)>>;
    fn get_role(&self) -> zbus::Result<u32>;
    fn get_state(&self) -> zbus::Result<Vec<u32>>;
    fn get_interfaces(&self) -> zbus::Result<Vec<String>>;
    #[zbus(property)]
    fn name(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn parent(&self) -> zbus::Result<(String, OwnedObjectPath)>;
}

#[proxy(interface = "org.a11y.atspi.Component")]
trait Component {
    fn get_extents(&self, coord_type: u32) -> zbus::Result<(i32, i32, i32, i32)>;
}

#[proxy(interface = "org.a11y.atspi.Text")]
trait AtspiText {
    fn get_text(&self, start: i32, end: i32) -> zbus::Result<String>;
    #[zbus(property)]
    fn character_count(&self) -> zbus::Result<i32>;
}

/// An object on the accessibility bus: the unique name of the application and a path.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ObjRef {
    pub bus: String,
    pub path: String,
}

impl ObjRef {
    fn new(bus: String, path: impl AsRef<str>) -> Self {
        Self {
            bus,
            path: path.as_ref().to_owned(),
        }
    }

    fn is_null(&self) -> bool {
        self.path == NULL_PATH || self.bus.is_empty()
    }
}

/// A proxy for one object. It sends nothing until it is used.
macro_rules! at {
    ($bus:expr, $proxy:ident, $r:expr) => {
        $proxy::builder(&$bus.conn)
            .destination($r.bus.as_str())
            .path($r.path.as_str())
            .cache_properties(zbus::proxy::CacheProperties::No)
            .build()
            .await
            .map_err(fail)?
    };
}

fn fail(e: zbus::Error) -> Fail {
    if is_gone(&e) {
        Fail::Gone
    } else {
        Fail::Failed(e.to_string())
    }
}

/// Whether a D-Bus error says the object, or the whole application, is no longer there.
/// Applications answer for an object that was destroyed with one of these.
pub fn is_gone(error: &zbus::Error) -> bool {
    use zbus::fdo::Error as Fdo;
    // GLib answers for a path that was unexported with "UnknownMethod" and this text.
    let missing_object = |text: &str| text.contains("Object does not exist");
    const NAMES: [&str; 6] = [
        "org.freedesktop.DBus.Error.ServiceUnknown",
        "org.freedesktop.DBus.Error.NameHasNoOwner",
        "org.freedesktop.DBus.Error.UnknownObject",
        "org.freedesktop.DBus.Error.UnknownInterface",
        "org.freedesktop.DBus.Error.InvalidArgs",
        "org.a11y.atspi.Error.Defunct",
    ];
    match error {
        zbus::Error::FDO(fdo) => {
            matches!(
                **fdo,
                Fdo::ServiceUnknown(_)
                    | Fdo::NameHasNoOwner(_)
                    | Fdo::UnknownObject(_)
                    | Fdo::UnknownInterface(_)
            ) || matches!(&**fdo, Fdo::UnknownMethod(text) if missing_object(text))
        }
        zbus::Error::MethodError(name, text, _) => {
            NAMES.contains(&name.as_str())
                || (name.as_str() == "org.freedesktop.DBus.Error.UnknownMethod"
                    && text.as_deref().is_some_and(missing_object))
        }
        _ => false,
    }
}

/// The accessibility bus of one desktop.
pub struct Bus {
    conn: Connection,
    dbus: DBusProxy<'static>,
}

impl Bus {
    /// Connects to the private accessibility bus. Its address comes from `org.a11y.Bus` on
    /// the desktop's own session bus (`session`), never from the environment or from X
    /// properties, which could name the bus of the user's real session.
    pub async fn connect(session: &Connection) -> Result<Self> {
        let failed =
            |what: &str, e: &dyn std::fmt::Display| Error::Accessibility(format!("{what}: {e}"));
        let proxy = A11yBusProxy::builder(session)
            .destination("org.a11y.Bus")
            .path("/org/a11y/bus")
            .build()
            .await
            .map_err(|e| failed("org.a11y.Bus", &e))?;
        let address = within("org.a11y.Bus.GetAddress", CALL_TIMEOUT, proxy.get_address())
            .await
            .map_err(|e| failed("the accessibility bus has no address", &e))?;
        let conn = zbus::connection::Builder::address(address.as_str())
            .build()
            .await
            .map_err(|e| failed("connect to the accessibility bus", &e))?;
        let dbus = DBusProxy::new(&conn)
            .await
            .map_err(|e| failed("the accessibility bus", &e))?;
        Ok(Self { conn, dbus })
    }

    /// The applications that have registered, by unique bus name.
    pub async fn apps(&self) -> std::result::Result<Vec<ObjRef>, Fail> {
        let root = ObjRef::new(REGISTRY.to_owned(), REGISTRY_ROOT);
        self.children(&root).await
    }

    /// The process that owns a bus name. The bus daemon answers, not the application, so
    /// this works for an application that hangs.
    pub async fn pid(&self, app: &str) -> std::result::Result<u32, Fail> {
        let name = BusName::try_from(app).map_err(|e| Fail::Failed(e.to_string()))?;
        self.dbus
            .get_connection_unix_process_id(name)
            .await
            .map_err(|e| Fail::Failed(e.to_string()))
    }

    /// The parent of an object, `None` for an application (its parent is the registry).
    pub async fn parent(&self, r: &ObjRef) -> std::result::Result<Option<ObjRef>, Fail> {
        let (bus, path) = at!(self, AccessibleProxy, r).parent().await.map_err(fail)?;
        let parent = ObjRef::new(bus, path.as_str());
        Ok((!parent.is_null() && parent.bus == r.bus).then_some(parent))
    }
}

/// The path of the root of every application on the bus.
pub fn is_app_root(r: &ObjRef) -> bool {
    r.path == REGISTRY_ROOT
}

impl Accessibles for Bus {
    type Ref = ObjRef;

    async fn role(&self, r: &ObjRef) -> std::result::Result<Role, Fail> {
        let role = at!(self, AccessibleProxy, r)
            .get_role()
            .await
            .map_err(fail)?;
        Ok(Role(role))
    }

    async fn states(&self, r: &ObjRef) -> std::result::Result<States, Fail> {
        let words = at!(self, AccessibleProxy, r)
            .get_state()
            .await
            .map_err(fail)?;
        Ok(States::from_words(&words))
    }

    async fn children(&self, r: &ObjRef) -> std::result::Result<Vec<ObjRef>, Fail> {
        let children = at!(self, AccessibleProxy, r)
            .get_children()
            .await
            .map_err(fail)?;
        Ok(children
            .into_iter()
            .map(|(bus, path)| ObjRef::new(bus, path.as_str()))
            .filter(|c| !c.is_null())
            .collect())
    }

    async fn name(&self, r: &ObjRef) -> std::result::Result<String, Fail> {
        at!(self, AccessibleProxy, r).name().await.map_err(fail)
    }

    async fn caps(&self, r: &ObjRef) -> std::result::Result<Caps, Fail> {
        let interfaces: HashMap<String, ()> = at!(self, AccessibleProxy, r)
            .get_interfaces()
            .await
            .map_err(fail)?
            .into_iter()
            .map(|i| (i, ()))
            .collect();
        Ok(Caps {
            component: interfaces.contains_key(COMPONENT),
            text: interfaces.contains_key(TEXT),
        })
    }

    async fn text(&self, r: &ObjRef, max_chars: usize) -> std::result::Result<Text, Fail> {
        let proxy = at!(self, AtspiTextProxy, r);
        let count = proxy.character_count().await.map_err(fail)?.max(0);
        let end = i32::try_from(max_chars).unwrap_or(i32::MAX).min(count);
        let text = if end == 0 {
            String::new()
        } else {
            proxy.get_text(0, end).await.map_err(fail)?
        };
        Ok(Text {
            text,
            truncated: end < count,
        })
    }

    async fn extents(&self, r: &ObjRef) -> std::result::Result<Rect, Fail> {
        let proxy = at!(self, ComponentProxy, r);
        let (x, y, width, height) = proxy.get_extents(COORD_WINDOW).await.map_err(fail)?;
        Ok(Rect::new(x, y, width, height))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::fdo::Error as Fdo;

    fn method_error(name: &'static str, text: &str) -> zbus::Error {
        zbus::Error::MethodError(
            zbus::names::OwnedErrorName::try_from(name).unwrap(),
            Some(text.to_owned()),
            zbus::Message::method_call("/", "Ping").build(&()).unwrap(),
        )
    }

    #[test]
    fn errors_for_a_destroyed_object_or_a_dead_app_mean_gone() {
        assert!(is_gone(&zbus::Error::FDO(Box::new(Fdo::ServiceUnknown(
            "x".into()
        )))));
        assert!(is_gone(&zbus::Error::FDO(Box::new(Fdo::UnknownObject(
            "x".into()
        )))));
        assert!(is_gone(&method_error(
            "org.a11y.atspi.Error.Defunct",
            "defunct"
        )));
        // GLib: an object that was unexported.
        assert!(is_gone(&zbus::Error::FDO(Box::new(Fdo::UnknownMethod(
            "Object does not exist at path \u{201c}/a/b\u{201d}".into()
        )))));
        assert!(is_gone(&method_error(
            "org.freedesktop.DBus.Error.UnknownMethod",
            "Object does not exist at path \u{201c}/a/b\u{201d}"
        )));
    }

    #[test]
    fn other_errors_do_not() {
        // A method that an object does not have is a bug, not a vanished object.
        assert!(!is_gone(&zbus::Error::FDO(Box::new(Fdo::UnknownMethod(
            "no such method".into()
        )))));
        assert!(!is_gone(&zbus::Error::FDO(Box::new(Fdo::Failed(
            "boom".into()
        )))));
        assert!(!is_gone(&zbus::Error::InvalidReply));
        assert!(!is_gone(&method_error(
            "org.freedesktop.DBus.Error.NoMemory",
            "oom"
        )));
    }
}
