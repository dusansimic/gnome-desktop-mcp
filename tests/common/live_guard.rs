//! The guard that every test of live mode goes through.
//!
//! Live mode acts on a real desktop. A test must therefore act only on a Shell that the
//! test itself started. Before a test gives a bus and a runtime directory to code that runs
//! in live mode, [`assert_private`] checks that they are not those of the session that runs
//! the test, and do not point at the session of the user in any other way.
//!
//! The guard is shared by the integration tests and the end-to-end tests with `#[path]`.
//! It has tests of its own, at the end of this file.

#![allow(dead_code)]

use std::path::{Path, PathBuf};

/// What the test process itself runs in: the session that must never be touched.
#[derive(Debug, Clone, Default)]
pub struct Inherited {
    pub bus_address: Option<String>,
    pub runtime_dir: Option<String>,
    pub wayland_display: Option<String>,
    pub uid: u32,
}

impl Inherited {
    pub fn from_process() -> Self {
        let var = |k: &str| std::env::var(k).ok().filter(|v| !v.is_empty());
        Self {
            bus_address: var("DBUS_SESSION_BUS_ADDRESS"),
            runtime_dir: var("XDG_RUNTIME_DIR"),
            wayland_display: var("WAYLAND_DISPLAY"),
            uid: rustix::process::getuid().as_raw(),
        }
    }
}

/// What a test wants to hand to code in live mode.
#[derive(Debug, Clone)]
pub struct Target<'a> {
    pub bus_address: &'a str,
    pub runtime_dir: &'a Path,
    pub wayland_display: Option<&'a str>,
}

/// The socket path of `unix:path=...` (or `unix:path=...,guid=...`). Other kinds of
/// address (abstract sockets, TCP, `unixexec`) are not private to a test, and are refused.
fn socket_of(address: &str) -> Result<PathBuf, String> {
    let rest = address
        .strip_prefix("unix:path=")
        .ok_or_else(|| format!("the bus address {address:?} is not of the form unix:path=..."))?;
    let path = rest.split(',').next().unwrap_or_default();
    if !Path::new(path).is_absolute() {
        return Err(format!("the socket path {path:?} is not absolute"));
    }
    Ok(PathBuf::from(path))
}

/// The path without `.` and `..` parts, worked out by name only (the path may not exist).
fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// The spellings of a path: as written, without `.` and `..`, and with links resolved, so
/// that a link to the session of the user is caught as well.
fn forms(path: &Path) -> Vec<PathBuf> {
    let mut forms = vec![path.to_path_buf(), normalize(path)];
    if let Ok(real) = path.canonicalize() {
        forms.push(real);
    }
    forms
}

fn same(a: &Path, b: &Path) -> bool {
    let (a, b) = (forms(a), forms(b));
    a.iter().any(|a| b.contains(a))
}

/// The directories where the session of a user lives. A target must not be directly in them.
fn session_dirs(uid: u32) -> Vec<PathBuf> {
    vec![
        PathBuf::from(format!("/run/user/{uid}")),
        PathBuf::from(format!("/var/run/user/{uid}")),
    ]
}

/// Checks that `target` is not the session of the test process and not directly in the
/// runtime directory of the user. Pure: all inputs are arguments.
pub fn check(inherited: &Inherited, target: &Target<'_>) -> Result<(), String> {
    let socket = socket_of(target.bus_address)?;
    if inherited.bus_address.as_deref() == Some(target.bus_address) {
        return Err(format!(
            "the target bus {} is the bus of this process (DBUS_SESSION_BUS_ADDRESS)",
            target.bus_address
        ));
    }
    if let Some(own) = &inherited.bus_address
        && let Ok(own_socket) = socket_of(own)
        && same(&own_socket, &socket)
    {
        return Err(format!(
            "the target socket {} is the socket of this process's session bus",
            socket.display()
        ));
    }
    if !target.runtime_dir.is_absolute() {
        return Err(format!(
            "the target runtime directory {} is not absolute",
            target.runtime_dir.display()
        ));
    }
    if let Some(own) = &inherited.runtime_dir
        && same(Path::new(own), target.runtime_dir)
    {
        return Err(format!(
            "the target runtime directory {} is the XDG_RUNTIME_DIR of this process",
            target.runtime_dir.display()
        ));
    }
    for dir in session_dirs(inherited.uid) {
        if same(&dir, target.runtime_dir) {
            return Err(format!(
                "the target runtime directory {} is the runtime directory of the user",
                target.runtime_dir.display()
            ));
        }
        if socket.parent().is_some_and(|parent| same(&dir, parent)) {
            return Err(format!(
                "the target socket {} lies directly in {}, which is where the session of the user keeps its bus",
                socket.display(),
                dir.display()
            ));
        }
    }
    if let (Some(own_display), Some(own_runtime)) =
        (&inherited.wayland_display, &inherited.runtime_dir)
        && let Some(display) = target.wayland_display
    {
        let own = Path::new(own_runtime).join(own_display);
        let ours = target.runtime_dir.join(display);
        if same(&own, &ours) {
            return Err(format!(
                "the target Wayland socket {} is the one of this process",
                ours.display()
            ));
        }
    }
    Ok(())
}

/// Panics unless the target is private to the test. Reads the environment of this process.
#[track_caller]
pub fn assert_private(bus_address: &str, runtime_dir: &Path, wayland_display: Option<&str>) {
    let target = Target {
        bus_address,
        runtime_dir,
        wayland_display,
    };
    if let Err(reason) = check(&Inherited::from_process(), &target) {
        panic!("REFUSED to run a live-mode test: {reason}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user() -> Inherited {
        Inherited {
            bus_address: Some("unix:path=/run/user/1000/bus".into()),
            runtime_dir: Some("/run/user/1000".into()),
            wayland_display: Some("wayland-0".into()),
            uid: 1000,
        }
    }

    fn target<'a>(bus: &'a str, runtime: &'a str, display: Option<&'a str>) -> Target<'a> {
        Target {
            bus_address: bus,
            runtime_dir: Path::new(runtime),
            wayland_display: display,
        }
    }

    fn refused(inherited: &Inherited, t: &Target<'_>) -> String {
        check(inherited, t).expect_err("the guard must refuse")
    }

    #[test]
    fn a_private_shell_is_accepted() {
        let t = target(
            "unix:path=/run/user/1000/gdm-1a2b3c4d/bus",
            "/run/user/1000/gdm-1a2b3c4d",
            Some("gdm-1a2b3c4d"),
        );
        assert_eq!(check(&user(), &t), Ok(()));
        // A GUID after the path is allowed.
        let t = target(
            "unix:path=/run/user/1000/gdm-1a2b3c4d/bus,guid=ab",
            "/run/user/1000/gdm-1a2b3c4d",
            None,
        );
        assert_eq!(check(&user(), &t), Ok(()));
    }

    #[test]
    fn the_bus_of_the_process_is_refused() {
        let t = target("unix:path=/run/user/1000/bus", "/run/user/1000/gdm-x", None);
        assert!(refused(&user(), &t).contains("bus of this process"));
        // The same socket with a different spelling of the address.
        let t = target(
            "unix:path=/run/user/1000/bus,guid=ab",
            "/run/user/1000/gdm-x",
            None,
        );
        assert!(refused(&user(), &t).contains("socket"), "guid form");
        let t = target(
            "unix:path=/run/user/1000/./bus",
            "/run/user/1000/gdm-x",
            None,
        );
        // A spelling with a dot is the same socket, and is refused too.
        assert!(check(&user(), &t).is_err());
    }

    #[test]
    fn the_runtime_directory_of_the_process_or_the_user_is_refused() {
        let t = target("unix:path=/tmp/private/bus", "/run/user/1000", None);
        assert!(refused(&user(), &t).contains("XDG_RUNTIME_DIR of this process"));
        // The process runs elsewhere (a container), but the target is the runtime dir of the uid.
        let mut other = user();
        other.runtime_dir = Some("/somewhere/else".into());
        assert!(refused(&other, &t).contains("runtime directory of the user"));
        // The same through the other spelling of the path.
        let t = target("unix:path=/tmp/private/bus", "/var/run/user/1000", None);
        assert!(check(&other, &t).is_err());
    }

    #[test]
    fn a_socket_directly_in_the_runtime_directory_is_refused() {
        let mut other = user();
        other.bus_address = None;
        other.runtime_dir = None;
        let t = target(
            "unix:path=/run/user/1000/some-bus",
            "/tmp/private-runtime",
            None,
        );
        assert!(refused(&other, &t).contains("lies directly in /run/user/1000"));
        // Another user's runtime dir is not ours to judge, but it is not ours either.
        let t = target("unix:path=/run/user/1001/bus", "/tmp/private-runtime", None);
        assert_eq!(check(&other, &t), Ok(()));
    }

    #[test]
    fn addresses_that_are_not_private_files_are_refused() {
        for bus in [
            "unix:abstract=/tmp/dbus-x",
            "tcp:host=localhost,port=1234",
            "unix:runtime=yes",
            "unix:path=relative/bus",
            "",
        ] {
            let t = target(bus, "/tmp/private", None);
            assert!(check(&user(), &t).is_err(), "{bus:?}");
        }
        let t = target("unix:path=/tmp/private/bus", "relative", None);
        assert!(refused(&user(), &t).contains("not absolute"));
    }

    #[test]
    fn the_wayland_socket_of_the_process_is_refused() {
        // The rule stands on its own: the runtime directories differ, the socket is one.
        let mut own = user();
        own.runtime_dir = Some("/tmp/a".into());
        own.wayland_display = Some("/tmp/shared/wayland-0".into());
        let t = target(
            "unix:path=/tmp/b/bus",
            "/tmp/b",
            Some("/tmp/shared/wayland-0"),
        );
        assert!(refused(&own, &t).contains("Wayland socket"));
        let t = target("unix:path=/tmp/b/bus", "/tmp/b", Some("wayland-b"));
        assert_eq!(check(&own, &t), Ok(()));
        // A runtime directory that is ours, written with `..`, is caught too.
        let t = target("unix:path=/tmp/b/bus", "/tmp/c/../a", None);
        assert!(refused(&own, &t).contains("XDG_RUNTIME_DIR of this process"));
    }

    #[test]
    fn links_to_the_session_of_the_user_are_followed() {
        let temp = std::env::temp_dir().join(format!("gdm-guard-{}", std::process::id()));
        std::fs::create_dir_all(&temp).unwrap();
        let link = temp.join("link");
        let real = temp.join("real");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // The "session" of this test is `real`; the target reaches it through a link.
        let inherited = Inherited {
            bus_address: None,
            runtime_dir: Some(real.display().to_string()),
            wayland_display: None,
            uid: 1000,
        };
        let t = Target {
            bus_address: "unix:path=/tmp/private/bus",
            runtime_dir: &link,
            wayland_display: None,
        };
        let reason = refused(&inherited, &t);
        let _ = std::fs::remove_dir_all(&temp);
        assert!(
            reason.contains("XDG_RUNTIME_DIR of this process"),
            "{reason}"
        );
    }

    #[test]
    #[should_panic(expected = "REFUSED to run a live-mode test")]
    fn assert_private_panics_for_the_environment_of_the_process() {
        // The process's own bus, if it has one, and a runtime dir that is its own. If the
        // test runs without a session, the runtime dir of the uid is refused all the same.
        let inherited = Inherited::from_process();
        let runtime = inherited
            .runtime_dir
            .clone()
            .unwrap_or_else(|| format!("/run/user/{}", inherited.uid));
        assert_private("unix:path=/tmp/private/bus", Path::new(&runtime), None);
    }
}
