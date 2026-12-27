//! Helpers for the tests of live mode.
//!
//! Live mode acts on a real desktop, so these tests never use one. Each test starts a
//! headless Shell of its own (the "harness"), and gives the code under test that Shell as
//! its "real" desktop. Every target goes through [`crate::live_guard`] first.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use gnome_desktop_mcp::desktop::{Desktop, DesktopOptions, LivePolicy, LiveTarget, Registry};
use zbus::Connection;

use crate::live_guard;
use crate::support::{self, TestDesktop, WAIT, options};

const CLOSER_UUID: &str = "gdm-test-closer@example.org";
const CLOSER_NAME: &str = "dev.dusansimic.GdmTestCloser";
const CLOSER_PATH: &str = "/dev/dusansimic/GdmTestCloser";

/// A headless Shell that the test started, standing in for the desktop of a user.
pub struct Harness {
    pub shell: TestDesktop,
    /// Holds the test extension; removed with the harness.
    closer_dir: Option<tempfile::TempDir>,
}

pub async fn harness() -> Harness {
    harness_with(options(), false).await
}

/// A harness with the test extension that can close sessions the way GNOME does.
pub async fn harness_with_closer() -> Harness {
    harness_with(options(), true).await
}

pub async fn harness_with(mut options: DesktopOptions, closer: bool) -> Harness {
    let closer_dir = closer.then(|| {
        let dir = tempfile::tempdir().expect("a temporary directory");
        let ext = dir.path().join("gnome-shell/extensions").join(CLOSER_UUID);
        fs::create_dir_all(&ext).unwrap();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/closer");
        for name in ["extension.js", "metadata.json"] {
            fs::copy(source.join(name), ext.join(name)).unwrap();
        }
        let system = std::env::var("XDG_DATA_DIRS")
            .unwrap_or_else(|_| "/usr/local/share:/usr/share".to_owned());
        options.env.push((
            "XDG_DATA_DIRS".into(),
            format!("{}:{system}", dir.path().display()),
        ));
        dir
    });
    let shell = support::open(options).await;
    let harness = Harness { shell, closer_dir };
    if closer {
        harness.enable_closer().await;
    }
    harness
}

impl Harness {
    pub fn bus_address(&self) -> String {
        self.shell.bus_address()
    }

    /// The target for live mode: this Shell, with the environment of its applications.
    /// Refuses, by panic, anything that could be the session of the user.
    pub fn target(&self) -> LiveTarget {
        let env: BTreeMap<String, String> = self.shell.app_env();
        let bus = self.bus_address();
        live_guard::assert_private(
            &bus,
            self.shell.runtime_dir(),
            env.get("WAYLAND_DISPLAY").map(String::as_str),
        );
        // What the code under test is given must be what the guard looked at.
        assert_eq!(env.get("DBUS_SESSION_BUS_ADDRESS"), Some(&bus));
        assert_eq!(
            env.get("XDG_RUNTIME_DIR").map(Path::new),
            Some(self.shell.runtime_dir())
        );
        LiveTarget::new(bus, env)
    }

    pub async fn open_live(&self) -> Desktop {
        Desktop::open_live(self.target())
            .await
            .unwrap_or_else(|e| panic!("could not open the live desktop: {e}"))
    }

    /// A registry that allows live mode on this Shell and nowhere else.
    pub fn registry(&self) -> Registry {
        Registry::new().with_live(LivePolicy::Fixed(self.target()))
    }

    /// A connection to the bus of the Shell.
    pub async fn bus(&self) -> Connection {
        zbus::connection::Builder::address(self.bus_address().as_str())
            .build()
            .await
            .expect("connect to the bus of the harness")
    }

    /// The settings of the Shell, as the keyfile backend stores them. The test compares
    /// it before and after live mode: live mode must not write settings.
    pub fn settings(&self) -> String {
        fs::read_to_string(self.settings_path()).expect("the settings keyfile")
    }

    pub fn settings_path(&self) -> PathBuf {
        self.shell.base_dir().join("cfg/glib-2.0/settings/keyfile")
    }

    async fn enable_closer(&self) {
        let conn = self.bus().await;
        let reply = conn
            .call_method(
                Some("org.gnome.Shell"),
                "/org/gnome/Shell",
                Some("org.gnome.Shell.Extensions"),
                "EnableExtension",
                &(CLOSER_UUID,),
            )
            .await
            .expect("EnableExtension");
        let enabled: bool = reply.body().deserialize().unwrap();
        assert!(enabled, "the Shell does not know the test extension");
        let dbus = zbus::fdo::DBusProxy::new(&conn).await.unwrap();
        let name = zbus::names::BusName::try_from(CLOSER_NAME).unwrap();
        let deadline = std::time::Instant::now() + WAIT;
        while !dbus.name_has_owner(name.clone()).await.unwrap() {
            assert!(
                std::time::Instant::now() < deadline,
                "the test extension did not start; Shell log: {}",
                fs::read_to_string(self.shell.log_dir().join("shell.log")).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn closer(&self, method: &str) -> zbus::Message {
        assert!(
            self.closer_dir.is_some(),
            "this harness has no test extension"
        );
        self.bus()
            .await
            .call_method(
                Some(CLOSER_NAME),
                CLOSER_PATH,
                Some(CLOSER_NAME),
                method,
                &(),
            )
            .await
            .unwrap_or_else(|e| panic!("{method}: {e}"))
    }

    /// The stop button of the top bar: stops every remote access session that began after
    /// the harness was made. Returns how many handles it stopped.
    pub async fn stop_sessions(&self) -> u32 {
        self.closer("StopHandles")
            .await
            .body()
            .deserialize()
            .unwrap()
    }

    /// How many remote access sessions have begun since the test extension was enabled.
    pub async fn sessions_seen(&self) -> u32 {
        self.closer("HandleCount")
            .await
            .body()
            .deserialize()
            .unwrap()
    }

    /// What the lock screen does to remote access: closes the sessions, refuses new ones.
    pub async fn inhibit_remote_access(&self) {
        self.closer("Inhibit").await;
    }

    pub async fn allow_remote_access(&self) {
        self.closer("Uninhibit").await;
    }

    /// Whether the Shell still answers, which it does as long as it runs.
    pub async fn shell_answers(&self) -> bool {
        self.shell.windows().await.is_ok()
    }
}

/// Ends a process that a test started, also when the test fails. Applications that live
/// mode launches survive their desktop, so the test must remove them itself.
pub struct KillOnDrop(pub u32);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        if let Some(pid) = rustix::process::Pid::from_raw(i32::try_from(self.0).unwrap_or(0)) {
            let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
        }
    }
}

/// Whether a process exists and is not a zombie.
pub fn is_running(pid: u32) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|stat| {
            stat.rsplit_once(')')
                .and_then(|(_, after)| after.split_whitespace().next().map(str::to_owned))
        })
        .is_some_and(|state| state != "Z")
}
