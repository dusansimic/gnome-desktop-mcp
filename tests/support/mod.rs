//! Starts an isolated headless GNOME Shell for desktop tests.
//!
//! This is a deliberately small version of what phase 1 builds in `src/desktop`.
//! It never talks to the developer's session bus: the child environment is built
//! from scratch and every bus connection uses the private address.

use std::collections::HashMap;
use std::fs::{self, File};
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use gnome_desktop_mcp::doctor::{self, SystemProbe};
use rustix::process::{Pid, Signal, kill_process_group};
use tempfile::TempDir;
use zbus::Connection;

const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);

/// Services the private bus may start. Anything else (keyring, online accounts,
/// calendar...) is not activatable.
const ALLOWED_SERVICES: [&str; 7] = [
    "ca.desrt.dconf",
    "org.freedesktop.impl.portal.desktop.gnome",
    "org.freedesktop.impl.portal.desktop.gtk",
    "org.freedesktop.impl.portal.PermissionStore",
    "org.freedesktop.portal.Desktop",
    "org.freedesktop.portal.Documents",
    "org.gnome.Shell.Screencast",
];

pub struct Desktop {
    dir: Option<TempDir>,
    children: Vec<Child>,
    pgid: Pid,
    conn: Option<Connection>,
}

/// What a stopped desktop was made of, so tests can check nothing is left.
pub struct Gone {
    pub dir: PathBuf,
    pub pgid: i32,
}

impl Desktop {
    /// Starts the desktop and waits until Mutter's remote desktop service is on the bus.
    /// On failure the logs are printed and everything is cleaned up.
    pub fn start() -> Result<Self, String> {
        let report = doctor::run(&SystemProbe);
        if !report.ok() {
            return Err(format!("doctor reports problems:\n{}", report.to_text()));
        }
        let base = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let dir = tempfile::Builder::new()
            .prefix("gdm-test-")
            .tempdir_in(base)
            .map_err(|e| format!("create temp dir: {e}"))?;

        // `launch` kills whatever it started if it fails, because the Drop of the
        // half-built desktop does that.
        let mut desktop = Desktop {
            dir: Some(dir),
            children: Vec::new(),
            pgid: Pid::from_raw(1).expect("pid 1 is valid"), // replaced by the first child
            conn: None,
        };
        if let Err(e) = desktop.launch() {
            desktop.print_logs();
            return Err(e);
        }
        Ok(desktop)
    }

    pub fn has_bus_name(&self, name: &str) -> bool {
        let conn = self.conn.as_ref().expect("bus is connected");
        name_has_owner(conn, name)
    }

    pub fn stop(mut self) -> Gone {
        self.teardown()
    }

    fn path(&self) -> &Path {
        self.dir.as_ref().expect("not stopped").path()
    }

    fn launch(&mut self) -> Result<(), String> {
        let root = self.path().to_owned();
        for sub in ["home", "cfg", "data", "cache", "state", "services", "rt"] {
            fs::create_dir(root.join(sub)).map_err(|e| format!("mkdir {sub}: {e}"))?;
        }
        let rt = root.join("rt");
        let bus = rt.join("bus");
        let address = format!("unix:path={}", bus.display());

        self.write_settings(&root)?;
        self.write_bus_config(&root, &bus)?;
        self.link_pipewire(&rt)?;

        let env = self.child_env(&root, &rt, &address);

        self.spawn(
            "dbus",
            "dbus-daemon",
            &[
                "--nofork",
                "--nopidfile",
                &format!("--config-file={}", root.join("dbus.conf").display()),
            ],
            &env,
        )?;
        self.wait_for(&format!("bus socket {}", bus.display()), || {
            bus.exists().then_some(())
        })?;
        let conn = zbus::block_on(async {
            zbus::connection::Builder::address(address.as_str())
                .build()
                .await
        })
        .map_err(|e| format!("connect to private bus: {e}"))?;
        // Starting the launcher by hand is needed because the private bus cannot
        // exec the AT-SPI services itself on some systems.
        let probe = SystemProbe;
        let launcher = doctor::find_atspi(&probe, "at-spi-bus-launcher")
            .ok_or("at-spi-bus-launcher not found")?;
        let registryd =
            doctor::find_atspi(&probe, "at-spi2-registryd").ok_or("at-spi2-registryd not found")?;
        let mut atspi_env = env.clone();
        atspi_env.insert("ATSPI_DBUS_IMPLEMENTATION".into(), "dbus-daemon".into());
        self.spawn(
            "atspi",
            launcher.to_str().expect("utf-8 path"),
            &["--launch-immediately"],
            &atspi_env,
        )?;
        self.wait_for("org.a11y.Bus", || {
            name_has_owner(&conn, "org.a11y.Bus").then_some(())
        })?;
        self.spawn(
            "atspi-registry",
            registryd.to_str().expect("utf-8 path"),
            &[],
            &atspi_env,
        )?;

        let wayland_display = format!("gdm-test-{}", std::process::id());
        self.spawn(
            "shell",
            "gnome-shell",
            &[
                "--headless",
                "--no-x11",
                &format!("--wayland-display={wayland_display}"),
                "--virtual-monitor",
                "1280x800",
            ],
            &env,
        )?;
        self.wait_for("org.gnome.Mutter.RemoteDesktop", || {
            name_has_owner(&conn, "org.gnome.Mutter.RemoteDesktop").then_some(())
        })?;
        self.conn = Some(conn);
        Ok(())
    }

    fn write_settings(&self, root: &Path) -> Result<(), String> {
        let dir = root.join("cfg/glib-2.0/settings");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        fs::write(dir.join("keyfile"), include_str!("keyfile.ini")).map_err(|e| e.to_string())
    }

    fn write_bus_config(&self, root: &Path, bus: &Path) -> Result<(), String> {
        let services = root.join("services");
        for name in ALLOWED_SERVICES {
            let file = format!("{name}.service");
            let source = Path::new("/usr/share/dbus-1/services").join(&file);
            if source.exists() {
                fs::copy(&source, services.join(&file)).map_err(|e| format!("{file}: {e}"))?;
            }
        }
        let config = format!(
            r#"<!DOCTYPE busconfig PUBLIC "-//freedesktop//DTD D-Bus Bus Configuration 1.0//EN" "http://www.freedesktop.org/standards/dbus/1.0/busconfig.dtd">
<busconfig>
  <type>session</type>
  <listen>unix:path={bus}</listen>
  <auth>EXTERNAL</auth>
  <servicedir>{services}</servicedir>
  <policy context="default">
    <allow send_destination="*" eavesdrop="true"/>
    <allow eavesdrop="true"/>
    <allow own="*"/>
  </policy>
</busconfig>
"#,
            bus = bus.display(),
            services = services.display(),
        );
        fs::write(root.join("dbus.conf"), config).map_err(|e| e.to_string())
    }

    fn link_pipewire(&self, rt: &Path) -> Result<(), String> {
        let real = std::env::var_os("XDG_RUNTIME_DIR").ok_or("XDG_RUNTIME_DIR is not set")?;
        symlink(Path::new(&real).join("pipewire-0"), rt.join("pipewire-0"))
            .map_err(|e| format!("link pipewire socket: {e}"))
    }

    /// The environment for every child. It starts empty so nothing of the
    /// developer's session (bus address, display, keyring) leaks in.
    fn child_env(&self, root: &Path, rt: &Path, address: &str) -> HashMap<String, String> {
        let mut env = HashMap::new();
        let inherit = [
            "PATH",
            "LANG",
            "LC_ALL",
            "XDG_DATA_DIRS",
            "XDG_CONFIG_DIRS",
            // The system bus is shared on purpose: logind lives there (or is mocked).
            "DBUS_SYSTEM_BUS_ADDRESS",
            "LIBGL_ALWAYS_SOFTWARE",
            "GALLIUM_DRIVER",
            "MESA_LOADER_DRIVER_OVERRIDE",
        ];
        for key in inherit {
            if let Ok(value) = std::env::var(key) {
                env.insert(key.to_owned(), value);
            }
        }
        let set = |env: &mut HashMap<String, String>, k: &str, v: &Path| {
            env.insert(k.to_owned(), v.display().to_string());
        };
        set(&mut env, "HOME", &root.join("home"));
        set(&mut env, "XDG_CONFIG_HOME", &root.join("cfg"));
        set(&mut env, "XDG_DATA_HOME", &root.join("data"));
        set(&mut env, "XDG_CACHE_HOME", &root.join("cache"));
        set(&mut env, "XDG_STATE_HOME", &root.join("state"));
        set(&mut env, "XDG_RUNTIME_DIR", rt);
        env.insert("GSETTINGS_BACKEND".into(), "keyfile".into());
        env.insert("DBUS_SESSION_BUS_ADDRESS".into(), address.to_owned());
        assert_ne!(
            std::env::var("DBUS_SESSION_BUS_ADDRESS").ok().as_deref(),
            Some(address),
            "refusing to use the developer's session bus"
        );
        env
    }

    fn spawn(
        &mut self,
        label: &str,
        program: &str,
        args: &[&str],
        env: &HashMap<String, String>,
    ) -> Result<(), String> {
        let log = File::create(self.path().join(format!("{label}.log")))
            .map_err(|e| format!("create log: {e}"))?;
        let group = if self.children.is_empty() {
            0
        } else {
            self.pgid.as_raw_nonzero().get()
        };
        let child = Command::new(program)
            .args(args)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(log.try_clone().map_err(|e| e.to_string())?)
            .stderr(log)
            .process_group(group)
            .spawn()
            .map_err(|e| format!("start {program}: {e}"))?;
        if self.children.is_empty() {
            self.pgid = Pid::from_child(&child);
        }
        self.children.push(child);
        Ok(())
    }

    /// Polls until `ready` returns something, a child dies, or the timeout passes.
    fn wait_for<T>(
        &mut self,
        what: &str,
        mut ready: impl FnMut() -> Option<T>,
    ) -> Result<T, String> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(value) = ready() {
                return Ok(value);
            }
            for child in &mut self.children {
                if let Ok(Some(status)) = child.try_wait() {
                    return Err(format!(
                        "a child exited with {status} while waiting for {what}"
                    ));
                }
            }
            if Instant::now() >= deadline {
                return Err(format!("timed out waiting for {what}"));
            }
            thread::sleep(POLL);
        }
    }

    fn print_logs(&self) {
        for log in ["shell.log", "atspi.log", "dbus.log"] {
            if let Ok(text) = fs::read_to_string(self.path().join(log)) {
                eprintln!("---- {log} ----\n{text}");
            }
        }
    }

    fn teardown(&mut self) -> Gone {
        self.conn = None;
        let dir = self.dir.take().expect("not stopped twice");
        let gone = Gone {
            dir: dir.path().to_owned(),
            pgid: self.pgid.as_raw_nonzero().get(),
        };
        if !self.children.is_empty() {
            let _ = kill_process_group(self.pgid, Signal::TERM);
            if !wait_until_gone(gone.pgid, STOP_TIMEOUT) {
                let _ = kill_process_group(self.pgid, Signal::KILL);
                wait_until_gone(gone.pgid, STOP_TIMEOUT);
            }
            for child in &mut self.children {
                let _ = child.wait();
            }
        }
        unmount_below(dir.path());
        if let Err(e) = dir.close() {
            eprintln!("could not remove {}: {e}", gone.dir.display());
        }
        gone
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        if self.dir.is_some() {
            self.teardown();
        }
    }
}

/// False on any error: callers poll, and a bus that does not answer yet has no owner yet.
fn name_has_owner(conn: &Connection, name: &str) -> bool {
    zbus::block_on(async {
        let proxy = zbus::fdo::DBusProxy::new(conn).await.ok()?;
        let name = zbus::names::BusName::try_from(name).ok()?;
        proxy.name_has_owner(name).await.ok()
    })
    .unwrap_or(false)
}

/// Pids of live (not zombie) processes in a process group.
pub fn live_processes(pgid: i32) -> Vec<i32> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|e| {
            let pid: i32 = e.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            // The command name may contain spaces and parentheses; fields follow the last ')'.
            let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
            let state = fields.next()?;
            let _ppid = fields.next()?;
            let group: i32 = fields.next()?.parse().ok()?;
            (group == pgid && state != "Z").then_some(pid)
        })
        .collect()
}

fn wait_until_gone(pgid: i32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if live_processes(pgid).is_empty() {
            return true;
        }
        thread::sleep(Duration::from_millis(20));
    }
    live_processes(pgid).is_empty()
}

/// The document portal mounts a FUSE filesystem in the runtime directory; a dead
/// mount would make removing the directory fail.
fn unmount_below(dir: &Path) {
    let Ok(mounts) = fs::read_to_string("/proc/self/mounts") else {
        return;
    };
    for line in mounts.lines() {
        let Some(point) = line.split_whitespace().nth(1) else {
            continue;
        };
        if Path::new(point).starts_with(dir) {
            let _ = Command::new("fusermount3")
                .args(["-u", "-z", point])
                .stdin(Stdio::null())
                .status();
        }
    }
}
