//! Starts and stops the private processes of an isolated desktop: a session bus with an
//! allowlist of services, the accessibility bus, and a headless GNOME Shell.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::unix::fs::symlink;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};
use zbus::Connection;
use zbus::fdo::DBusProxy;
use zbus::names::BusName;

use super::config::{
    ALLOWED_SERVICES, DesktopOptions, Dirs, SKIP_VERSION_CHECK_VAR, bus_config, check_env,
    child_env, keyfile, monitors_xml, shell_args,
};
use super::procs::Procs;
use super::watchdog::{self, Watchdog};
use super::{AppState, Launched, apps};
use crate::doctor::{self, SystemProbe};
use crate::error::{CALL_TIMEOUT, Error, Result, within};
use crate::shell::{BUS_NAME as EXTENSION_BUS_NAME, EXTENSION_JS, EXTENSION_METADATA};

pub const MAX_ISOLATED_DESKTOPS: usize = 4;
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);
const TERM_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(25);
const LOG_TAIL_LINES: usize = 25;

static OPEN: AtomicUsize = AtomicUsize::new(0);

/// One of the (at most four) isolated desktops of this process.
struct Slot;

impl Slot {
    fn acquire() -> Result<Self> {
        OPEN.try_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
            (n < MAX_ISOLATED_DESKTOPS).then_some(n + 1)
        })
        .map(|_| Slot)
        .map_err(|_| Error::TooManyDesktops(MAX_ISOLATED_DESKTOPS))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        OPEN.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The processes and directories of one isolated desktop. Dropping it cleans up.
pub(super) struct Isolated {
    dirs: Dirs,
    env: BTreeMap<String, String>,
    wayland_display: String,
    children: Vec<(String, Child)>,
    procs: Procs,
    pgid: Option<i32>,
    watchdog: Option<Watchdog>,
    torn_down: bool,
    _slot: Slot,
}

impl Isolated {
    /// Starts everything and returns once the Shell and its helper extension are on the bus.
    /// Anything half-started is cleaned up if this fails.
    pub(super) async fn start(options: &DesktopOptions) -> Result<(Self, Connection)> {
        options.validate()?;
        let slot = Slot::acquire()?;
        let runtime_parent = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .ok_or_else(|| Error::StartupFailed("XDG_RUNTIME_DIR is not set".into()))?;
        let dirs = Dirs::new(&runtime_parent, &std::env::temp_dir(), &random_token()?);
        dirs.check_socket_paths()?;
        create_dirs(&dirs)?;

        let wayland_display = dirs
            .runtime
            .file_name()
            .and_then(OsStr::to_str)
            .expect("generated name is utf-8")
            .to_owned();
        let watchdog = Watchdog::spawn(&dirs.runtime, &dirs.base).map_err(|e| {
            Error::StartupFailed(format!("cannot start the cleanup helper (setsid, sh): {e}"))
        })?;
        let env = child_env(|k| std::env::var(k).ok(), &dirs, &options.env);
        let mut iso = Isolated {
            dirs,
            env,
            wayland_display,
            children: Vec::new(),
            procs: Procs::default(),
            pgid: None,
            watchdog: Some(watchdog),
            torn_down: false,
            _slot: slot,
        };
        match iso.boot(options).await {
            Ok(conn) => Ok((iso, conn)),
            Err(e) => Err(iso.startup_error(e)),
        }
    }

    pub(super) fn dirs(&self) -> &Dirs {
        &self.dirs
    }

    pub(super) fn shell_pid(&self) -> Option<u32> {
        self.children
            .iter()
            .find(|(label, _)| label == "shell")
            .map(|(_, c)| c.id())
    }

    /// Runs a program on the desktop, with its output in a log file.
    pub(super) fn launch(
        &self,
        command: &[String],
        cwd: Option<&Path>,
        env: &[(String, String)],
    ) -> Result<Launched> {
        let Some((program, args)) = command.split_first() else {
            return Err(Error::InvalidArgument("the command is empty".into()));
        };
        check_env(env)?;
        if let Some(cwd) = cwd
            && !cwd.is_dir()
        {
            return Err(Error::InvalidArgument(format!(
                "cwd {} is not a directory",
                cwd.display()
            )));
        }
        let log = self.procs.next_log(&self.dirs.logs());
        let mut app_env = self.env.clone();
        app_env.insert("WAYLAND_DISPLAY".into(), self.wayland_display.clone());
        app_env.extend(env.iter().cloned());
        let mut cmd = self.command(program, args, &app_env, &log)?;
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        let child = cmd
            .spawn()
            .map_err(|e| Error::LaunchFailed(format!("start {program}: {e}")))?;
        let pid = self.procs.add(child);
        Ok(Launched { pid, log })
    }

    /// Whether a program started with [`Self::launch`] still runs.
    pub(super) fn app_state(&self, pid: u32) -> Option<AppState> {
        self.procs.state(pid)
    }

    /// The environment of the programs on this desktop.
    pub(super) fn app_env(&self) -> BTreeMap<String, String> {
        let mut env = self.env.clone();
        env.insert("WAYLAND_DISPLAY".into(), self.wayland_display.clone());
        env
    }

    /// Where the applications on this desktop find desktop files.
    pub(super) fn data_dirs(&self) -> Vec<PathBuf> {
        apps::data_dirs(
            self.env.get("XDG_DATA_HOME").map(String::as_str),
            self.env.get("XDG_DATA_DIRS").map(String::as_str),
        )
    }

    async fn boot(&mut self, options: &DesktopOptions) -> Result<Connection> {
        let dirs = self.dirs.clone();
        write_files(&dirs, options)?;
        // Mutter's screen cast connects to PipeWire in the runtime dir.
        let pipewire = runtime_parent_pipewire()?;
        symlink(&pipewire, dirs.runtime.join("pipewire-0"))
            .map_err(|e| Error::StartupFailed(format!("link the PipeWire socket: {e}")))?;

        let env = self.env.clone();
        let config = format!("--config-file={}", dirs.base.join("dbus.conf").display());
        self.spawn(
            "dbus",
            "dbus-daemon",
            &["--nofork", "--nopidfile", &config],
            &env,
        )?;
        // The socket file appears before dbus-daemon listens, so only a connect tells.
        let address = dirs.bus_address();
        let conn = self
            .wait_for(
                &format!("the bus to accept connections at {address}"),
                || connect_if_ready(&address),
            )
            .await??;
        let dbus = DBusProxy::new(&conn).await?;

        // The launcher cannot be started by the private bus (permission denied), so start
        // it and the registry by hand.
        let probe = SystemProbe::without_session();
        let find = |name: &str| {
            doctor::find_atspi(&probe, name)
                .ok_or_else(|| Error::StartupFailed(format!("{name} not found")))
        };
        let launcher = find("at-spi-bus-launcher")?;
        let registryd = find("at-spi2-registryd")?;
        let mut atspi_env = env.clone();
        atspi_env.insert("ATSPI_DBUS_IMPLEMENTATION".into(), "dbus-daemon".into());
        self.spawn(
            "atspi",
            launcher.as_os_str(),
            &["--launch-immediately"],
            &atspi_env,
        )?;
        self.wait_for_name(&dbus, "org.a11y.Bus").await?;
        self.spawn("atspi-registry", registryd.as_os_str(), &[], &atspi_env)?;

        // Portals started on demand must know the display, so tell the bus before the
        // Shell creates it.
        let mut activation = HashMap::new();
        activation.insert("WAYLAND_DISPLAY", self.wayland_display.as_str());
        within(
            "UpdateActivationEnvironment",
            CALL_TIMEOUT,
            dbus.update_activation_environment(activation),
        )
        .await?;

        let args = shell_args(&self.wayland_display, options);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        self.spawn("shell", "gnome-shell", &args, &env)?;
        self.wait_for_name(&dbus, "org.gnome.Mutter.RemoteDesktop")
            .await?;
        self.wait_for_name(&dbus, EXTENSION_BUS_NAME).await?;
        Ok(conn)
    }

    fn command(
        &self,
        program: impl AsRef<OsStr>,
        args: &[impl AsRef<OsStr>],
        env: &BTreeMap<String, String>,
        log: &Path,
    ) -> Result<Command> {
        let log = File::create(log)?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_clear()
            .envs(env)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            // The first process leads the group; the others join it.
            .process_group(self.pgid.unwrap_or(0));
        Ok(cmd)
    }

    fn spawn(
        &mut self,
        label: &str,
        program: impl AsRef<OsStr>,
        args: &[&str],
        env: &BTreeMap<String, String>,
    ) -> Result<()> {
        let log = self.dirs.logs().join(format!("{label}.log"));
        let program = program.as_ref();
        let child = self
            .command(program, args, env, &log)?
            .spawn()
            .map_err(|e| {
                Error::StartupFailed(format!("start {}: {e}", program.to_string_lossy()))
            })?;
        if self.pgid.is_none() {
            let pid = child.id() as i32;
            self.pgid = Some(pid);
            if let Some(dog) = &mut self.watchdog {
                dog.set_leader(pid)?;
            }
        }
        self.children.push((label.to_owned(), child));
        Ok(())
    }

    /// Polls until `ready` returns something, a child dies, or the timeout passes.
    async fn wait_for<T, F: Future<Output = Option<T>>>(
        &mut self,
        what: &str,
        mut ready: impl FnMut() -> F,
    ) -> Result<T> {
        let deadline = Instant::now() + STARTUP_TIMEOUT;
        loop {
            if let Some(value) = ready().await {
                return Ok(value);
            }
            for (label, child) in &mut self.children {
                if let Ok(Some(status)) = child.try_wait() {
                    return Err(Error::StartupFailed(format!(
                        "{label} exited with {status} while waiting for {what}"
                    )));
                }
            }
            if Instant::now() >= deadline {
                return Err(Error::StartupFailed(format!(
                    "timed out waiting for {what}"
                )));
            }
            tokio::time::sleep(POLL).await;
        }
    }

    async fn wait_for_name(&mut self, dbus: &DBusProxy<'_>, name: &str) -> Result<()> {
        let bus_name = BusName::try_from(name).expect("valid bus name");
        self.wait_for(&format!("{name} on the bus"), || async {
            dbus.name_has_owner(bus_name.clone())
                .await
                .ok()?
                .then_some(())
        })
        .await
    }

    /// Turns any error from starting up into `startup_failed` with the end of the logs
    /// attached: once we return, they are deleted.
    pub(super) fn startup_error(&self, error: Error) -> Error {
        let mut out = match error {
            Error::StartupFailed(message) => message,
            other => other.to_string(),
        };
        for log in ["shell", "dbus", "atspi"] {
            let path = self.dirs.logs().join(format!("{log}.log"));
            if let Ok(text) = fs::read_to_string(&path) {
                let lines: Vec<&str> = text.lines().collect();
                let tail = lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n");
                if !tail.is_empty() {
                    out.push_str(&format!("\n---- {log}.log ----\n{tail}"));
                }
            }
        }
        Error::StartupFailed(out)
    }

    /// Stops everything and removes the directories. Safe to call twice.
    pub(super) fn teardown(&mut self) {
        if std::mem::replace(&mut self.torn_down, true) {
            return;
        }
        if let Some(pgid) = self.pgid {
            terminate_group(pgid);
        }
        // The watchdog removes what is left: stray processes, mounts, directories. It must
        // run before we reap, because an app that left the group is still alive until now.
        if let Some(mut dog) = self.watchdog.take()
            && let Err(e) = dog.finish()
        {
            eprintln!(
                "gnome-desktop-mcp: cleanup of {}: {e}",
                self.dirs.base.display()
            );
        }
        reap(
            self.children
                .iter_mut()
                .map(|(_, c)| c)
                .chain(self.procs.children_mut()),
        );
        for dir in [&self.dirs.runtime, &self.dirs.base] {
            if dir.exists() {
                eprintln!("gnome-desktop-mcp: {} was not removed", dir.display());
            }
        }
    }
}

impl Drop for Isolated {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// Connects to the bus. `None` means that it does not listen yet; other errors are final.
async fn connect_if_ready(address: &str) -> Option<Result<Connection>> {
    // A bus that accepts but never answers must not hang the start.
    let connect = zbus::connection::Builder::address(address).build();
    match within("connect to the bus", STARTUP_TIMEOUT, connect).await {
        Err(Error::Dbus(zbus::Error::Connection(e, _)))
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            None
        }
        result => Some(result),
    }
}

fn terminate_group(pgid: i32) {
    let Some(pid) = Pid::from_raw(pgid) else {
        return;
    };
    let _ = kill_process_group(pid, Signal::TERM);
    let deadline = Instant::now() + TERM_TIMEOUT;
    while Instant::now() < deadline && !group_members(pgid).is_empty() {
        std::thread::sleep(Duration::from_millis(20));
    }
    if !group_members(pgid).is_empty() {
        let _ = kill_process_group(pid, Signal::KILL);
    }
}

/// Collects exited children so they do not stay zombies, without ever blocking for long.
fn reap<'a>(children: impl Iterator<Item = &'a mut Child>) {
    let deadline = Instant::now() + TERM_TIMEOUT;
    for child in children {
        while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// Live (not zombie) processes of a group.
fn group_members(pgid: i32) -> Vec<i32> {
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

fn random_hex<const N: usize>() -> Result<String> {
    let mut bytes = [0u8; N];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Eight hex digits: names the directories of a desktop and the files of a recording.
pub(crate) fn random_token() -> Result<String> {
    random_hex::<4>()
}

/// Sixteen hex digits, for ids that a caller must not be able to guess by counting.
pub(crate) fn random_id() -> Result<String> {
    random_hex::<8>()
}

fn runtime_parent_pipewire() -> Result<PathBuf> {
    let dir = std::env::var_os("XDG_RUNTIME_DIR")
        .ok_or_else(|| Error::StartupFailed("XDG_RUNTIME_DIR is not set".into()))?;
    let socket = Path::new(&dir).join("pipewire-0");
    if socket.exists() {
        Ok(socket)
    } else {
        Err(Error::StartupFailed(format!(
            "no PipeWire socket at {}",
            socket.display()
        )))
    }
}

fn create_dirs(dirs: &Dirs) -> Result<()> {
    let failed = |what: &Path, e: std::io::Error| {
        Error::StartupFailed(format!("create {}: {e}", what.display()))
    };
    watchdog::create_owned_dir(&dirs.runtime).map_err(|e| failed(&dirs.runtime, e))?;
    if let Err(e) = watchdog::create_owned_dir(&dirs.base) {
        // Nothing runs yet and we made this one a moment ago, so it is ours to remove.
        let _ = fs::remove_dir_all(&dirs.runtime);
        return Err(failed(&dirs.base, e));
    }
    for sub in [
        dirs.home(),
        dirs.config(),
        dirs.data(),
        dirs.cache(),
        dirs.state(),
        dirs.services(),
        dirs.logs(),
    ] {
        fs::create_dir(&sub).map_err(|e| failed(&sub, e))?;
    }
    Ok(())
}

fn write_files(dirs: &Dirs, options: &DesktopOptions) -> Result<()> {
    let settings = dirs.config().join("glib-2.0/settings");
    fs::create_dir_all(&settings)?;
    fs::write(
        settings.join("keyfile"),
        keyfile(
            &options.keyboard_layouts,
            options.notifications,
            std::env::var_os(SKIP_VERSION_CHECK_VAR).is_some_and(|v| v == "1"),
        ),
    )?;
    fs::write(dirs.config().join("monitors.xml"), monitors_xml(options))?;
    fs::write(dirs.base.join("dbus.conf"), bus_config(dirs))?;

    let data_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".to_owned());
    for name in ALLOWED_SERVICES {
        let file = format!("{name}.service");
        let source = data_dirs
            .split(':')
            .filter(|d| !d.is_empty())
            .map(|d| Path::new(d).join("dbus-1/services").join(&file))
            .find(|p| p.exists());
        if let Some(source) = source {
            fs::copy(&source, dirs.services().join(&file))
                .map_err(|e| Error::StartupFailed(format!("copy {}: {e}", source.display())))?;
        }
    }

    let extension = dirs.extension();
    fs::create_dir_all(&extension)?;
    fs::write(extension.join("extension.js"), EXTENSION_JS)?;
    fs::write(extension.join("metadata.json"), EXTENSION_METADATA)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_most_four_slots() {
        let held: Vec<Slot> = (0..MAX_ISOLATED_DESKTOPS)
            .map(|_| Slot::acquire().unwrap())
            .collect();
        assert_eq!(Slot::acquire().err().unwrap().code(), "too_many_desktops");
        drop(held);
        assert!(Slot::acquire().is_ok(), "slots are released");
    }

    #[test]
    fn tokens_are_short_and_unique() {
        let a = random_token().unwrap();
        let b = random_token().unwrap();
        assert_eq!(a.len(), 8);
        assert_ne!(a, b);
        let (a, b) = (random_id().unwrap(), random_id().unwrap());
        assert_eq!(a.len(), 16);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[tokio::test]
    async fn the_bus_is_ready_only_when_it_listens() {
        use rustix::net::{AddressFamily, SocketAddrUnix, SocketType};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bus");
        let address = format!("unix:path={}", path.display());
        assert!(connect_if_ready(&address).await.is_none(), "no socket");

        let socket = rustix::net::socket(AddressFamily::UNIX, SocketType::STREAM, None).unwrap();
        rustix::net::bind(&socket, &SocketAddrUnix::new(&path).unwrap()).unwrap();
        assert!(connect_if_ready(&address).await.is_none(), "not listening");

        rustix::net::listen(&socket, 1).unwrap();
        let peer = std::thread::spawn(move || drop(rustix::net::accept(&socket).unwrap()));
        assert!(matches!(connect_if_ready(&address).await, Some(Err(_))));
        peer.join().unwrap();
    }

    #[test]
    fn group_members_ignores_a_group_that_does_not_exist() {
        assert!(group_members(i32::MAX).is_empty());
    }
}
