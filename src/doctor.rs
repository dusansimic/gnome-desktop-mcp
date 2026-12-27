//! `doctor`: checks that the machine can run the server.
//!
//! The decision logic only talks to a [`Probe`], so tests can use a fake one.
//! [`SystemProbe`] is the real thing; every subprocess and bus call it makes has a timeout.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::extension::{self, Installed, Running};
use crate::shell::EXTENSION_UUID;

const SUPPORTED_SHELL_MAJOR: u32 = 50;
const GST_ELEMENTS: [&str; 8] = [
    "pipewiresrc",
    "videoconvert",
    "videorate",
    "vp8enc",
    "vp8dec",
    "webmmux",
    "matroskademux",
    "appsink",
];
/// Where distributions put the AT-SPI helper programs (they are not on `PATH`).
const ATSPI_DIRS: [&str; 5] = [
    "/usr/libexec",
    "/usr/lib/at-spi2-core",
    "/usr/lib64/at-spi2-core",
    "/usr/lib/at-spi2",
    "/usr/lib/x86_64-linux-gnu/at-spi2-core",
];
const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Warn,
    Fail,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    pub name: String,
    pub status: Status,
    pub message: String,
    pub hint: Option<String>,
}

impl Check {
    fn ok(name: &str, message: impl Into<String>) -> Self {
        Self::new(name, Status::Ok, message, None)
    }

    fn warn(name: &str, message: impl Into<String>, hint: &str) -> Self {
        Self::new(name, Status::Warn, message, Some(hint))
    }

    fn fail(name: &str, message: impl Into<String>, hint: &str) -> Self {
        Self::new(name, Status::Fail, message, Some(hint))
    }

    fn new(name: &str, status: Status, message: impl Into<String>, hint: Option<&str>) -> Self {
        Self {
            name: name.to_owned(),
            status,
            message: message.into(),
            hint: hint.map(str::to_owned),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Report {
    pub ok: bool,
    pub checks: Vec<Check>,
}

impl Report {
    fn new(checks: Vec<Check>) -> Self {
        let ok = checks.iter().all(|c| c.status != Status::Fail);
        Self { ok, checks }
    }

    /// True when no required check failed.
    pub fn ok(&self) -> bool {
        self.ok
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).expect("report serializes")
    }

    pub fn to_text(&self) -> String {
        let width = self.checks.iter().map(|c| c.name.len()).max().unwrap_or(0);
        let mut out = String::new();
        for c in &self.checks {
            let tag = match c.status {
                Status::Ok => "ok  ",
                Status::Warn => "warn",
                Status::Fail => "fail",
            };
            out.push_str(&format!("{tag}  {:width$}  {}", c.name, c.message));
            if let Some(hint) = &c.hint {
                out.push_str(&format!("  (hint: {hint})"));
            }
            out.push('\n');
        }
        out
    }
}

/// Everything `doctor` needs to know about the machine.
pub trait Probe {
    /// Looks a program up on `PATH`.
    fn find_in_path(&self, program: &str) -> Option<PathBuf>;
    fn path_exists(&self, path: &Path) -> bool;
    fn env(&self, key: &str) -> Option<String>;
    /// Runs a program and returns its stdout. `Err` also covers a timeout.
    fn run(&self, program: &Path, args: &[&str]) -> Result<String, String>;
    /// Whether `name` has an owner on the system bus.
    fn system_bus_name_has_owner(&self, name: &str) -> Result<bool, String>;
    /// The text of a file, or `None` if it cannot be read.
    fn read_file(&self, path: &Path) -> Option<String>;
    /// What the session says about live mode, or `None` if there is no session bus in the
    /// environment. Only reads: it never changes anything in the session.
    fn session(&self) -> Option<SessionFacts>;
}

/// What a session bus tells, for the checks of live mode. A field is `None` when it could
/// not be asked.
#[derive(Debug, Clone, Default)]
pub struct SessionFacts {
    pub shell_version: Option<String>,
    pub extension: Option<Running>,
    pub helper_on_bus: Option<bool>,
    pub accessibility: Option<bool>,
}

pub fn run(probe: &dyn Probe) -> Report {
    let mut checks = vec![
        check_gnome_shell(probe),
        check_program(
            probe,
            "dbus-daemon",
            "dbus-daemon",
            "sudo dnf install dbus-daemon",
        ),
    ];
    checks.push(check_atspi(probe, "at-spi-bus-launcher"));
    checks.push(check_atspi(probe, "at-spi2-registryd"));
    checks.push(check_pipewire(probe));
    checks.extend(GST_ELEMENTS.iter().map(|e| check_gst_element(probe, e)));
    checks.push(check_logind(probe));
    checks.push(check_extension(probe));
    // Live mode: warnings only. An isolated desktop needs none of this.
    let session = probe.session();
    checks.push(check_live_session(probe));
    checks.push(check_live_shell(session.as_ref()));
    checks.push(check_live_extension(probe, session.as_ref()));
    checks.push(check_live_accessibility(session.as_ref()));
    Report::new(checks)
}

/// Extracts the major version from `gnome-shell --version` output ("GNOME Shell 50.6").
pub fn parse_shell_major(output: &str) -> Option<u32> {
    let version = output.trim().rsplit(' ').next()?;
    version.split('.').next()?.parse().ok()
}

fn check_gnome_shell(probe: &dyn Probe) -> Check {
    const NAME: &str = "gnome-shell";
    let Some(path) = probe.find_in_path("gnome-shell") else {
        return Check::fail(NAME, "not found", "sudo dnf install gnome-shell");
    };
    let output = match probe.run(&path, &["--version"]) {
        Ok(out) => out,
        Err(e) => {
            return Check::fail(
                NAME,
                format!("{} --version failed: {e}", path.display()),
                "reinstall gnome-shell",
            );
        }
    };
    match parse_shell_major(&output) {
        Some(SUPPORTED_SHELL_MAJOR) => {
            Check::ok(NAME, format!("{} ({})", output.trim(), path.display()))
        }
        Some(major) => Check::warn(
            NAME,
            format!("version {major} is not tested ({})", path.display()),
            &format!("use GNOME {SUPPORTED_SHELL_MAJOR}; other versions may break"),
        ),
        None => Check::warn(
            NAME,
            format!("cannot read version from {:?}", output.trim()),
            &format!("use GNOME {SUPPORTED_SHELL_MAJOR}"),
        ),
    }
}

fn check_program(probe: &dyn Probe, name: &str, program: &str, hint: &str) -> Check {
    match probe.find_in_path(program) {
        Some(path) => Check::ok(name, path.display().to_string()),
        None => Check::fail(name, "not found", hint),
    }
}

/// Finds an AT-SPI helper program, which distributions install outside `PATH`.
pub fn find_atspi(probe: &dyn Probe, program: &str) -> Option<PathBuf> {
    ATSPI_DIRS
        .iter()
        .map(|dir| Path::new(dir).join(program))
        .find(|p| probe.path_exists(p))
}

fn check_atspi(probe: &dyn Probe, program: &str) -> Check {
    match find_atspi(probe, program) {
        Some(path) => Check::ok(program, path.display().to_string()),
        None => Check::fail(program, "not found", "sudo dnf install at-spi2-core"),
    }
}

fn check_pipewire(probe: &dyn Probe) -> Check {
    const NAME: &str = "pipewire";
    const HINT: &str = "sudo dnf install pipewire wireplumber, then start the pipewire service";
    let Some(dir) = probe.env("XDG_RUNTIME_DIR") else {
        return Check::fail(NAME, "XDG_RUNTIME_DIR is not set", HINT);
    };
    let socket = Path::new(&dir).join("pipewire-0");
    if probe.path_exists(&socket) {
        Check::ok(NAME, socket.display().to_string())
    } else {
        Check::fail(NAME, format!("no socket at {}", socket.display()), HINT)
    }
}

fn check_gst_element(probe: &dyn Probe, element: &str) -> Check {
    let name = format!("gst:{element}");
    let hint = match element {
        "pipewiresrc" => "sudo dnf install pipewire-gstreamer",
        "vp8enc" | "vp8dec" | "webmmux" | "matroskademux" | "videorate" => {
            "sudo dnf install gstreamer1-plugins-good"
        }
        _ => "sudo dnf install gstreamer1-plugins-base",
    };
    let Some(inspect) = probe.find_in_path("gst-inspect-1.0") else {
        return Check::fail(
            &name,
            "gst-inspect-1.0 not found",
            "sudo dnf install gstreamer1",
        );
    };
    match probe.run(&inspect, &["--exists", element]) {
        Ok(_) => Check::ok(&name, "available"),
        Err(_) => Check::fail(&name, "missing", hint),
    }
}

fn check_logind(probe: &dyn Probe) -> Check {
    const NAME: &str = "logind";
    const HINT: &str = "gnome-shell needs org.freedesktop.login1 on the system bus; in a container start a mock (see ci/with-services.sh)";
    match probe.system_bus_name_has_owner("org.freedesktop.login1") {
        Ok(true) => Check::ok(NAME, "org.freedesktop.login1 is available"),
        Ok(false) => Check::fail(NAME, "org.freedesktop.login1 has no owner", HINT),
        Err(e) => Check::fail(NAME, format!("system bus: {e}"), HINT),
    }
}

fn check_extension(probe: &dyn Probe) -> Check {
    const NAME: &str = "extension";
    let mut dirs = Vec::new();
    match (probe.env("XDG_DATA_HOME"), probe.env("HOME")) {
        (Some(d), _) if !d.is_empty() => dirs.push(PathBuf::from(d)),
        (_, Some(home)) => dirs.push(Path::new(&home).join(".local/share")),
        _ => {}
    }
    let data_dirs = probe
        .env("XDG_DATA_DIRS")
        .unwrap_or_else(|| "/usr/local/share:/usr/share".to_owned());
    dirs.extend(
        data_dirs
            .split(':')
            .filter(|d| !d.is_empty())
            .map(PathBuf::from),
    );

    let found = dirs
        .iter()
        .map(|d| d.join("gnome-shell/extensions").join(EXTENSION_UUID))
        .find(|p| probe.path_exists(&p.join("metadata.json")));
    match found {
        Some(path) => Check::ok(NAME, path.display().to_string()),
        None => Check::warn(
            NAME,
            format!("{EXTENSION_UUID} is not installed"),
            "only needed for live mode; isolated desktops load it themselves",
        ),
    }
}

const LIVE_ONLY: &str = "only needed for live mode";

fn check_live_session(probe: &dyn Probe) -> Check {
    const NAME: &str = "live:session";
    match probe.env("XDG_SESSION_TYPE").as_deref() {
        Some("wayland") => Check::ok(NAME, "this is a Wayland session"),
        Some(other) if !other.is_empty() => Check::warn(
            NAME,
            format!("the session type is {other}; live mode needs Wayland"),
            LIVE_ONLY,
        ),
        _ => Check::warn(
            NAME,
            "XDG_SESSION_TYPE is not set; this is not a graphical session",
            "run doctor from a terminal in the session you want to control (live mode only)",
        ),
    }
}

fn check_live_shell(session: Option<&SessionFacts>) -> Check {
    const NAME: &str = "live:shell";
    let Some(session) = session else {
        return Check::warn(
            NAME,
            "no session bus in the environment (DBUS_SESSION_BUS_ADDRESS is not set)",
            LIVE_ONLY,
        );
    };
    let Some(version) = &session.shell_version else {
        return Check::warn(
            NAME,
            "the session bus has no GNOME Shell that answers",
            "live mode needs GNOME Shell in the session you run the server in",
        );
    };
    match parse_shell_major(&format!("GNOME Shell {version}")) {
        Some(SUPPORTED_SHELL_MAJOR) => Check::ok(NAME, format!("GNOME Shell {version} is running")),
        _ => Check::warn(
            NAME,
            format!("the running GNOME Shell {version} is not tested"),
            &format!("use GNOME {SUPPORTED_SHELL_MAJOR}; other versions may break"),
        ),
    }
}

/// The helper extension in the session of the user: installed, current, enabled, running.
fn check_live_extension(probe: &dyn Probe, session: Option<&SessionFacts>) -> Check {
    const NAME: &str = "live:extension";
    const INSTALL: &str = "run `gnome-desktop-mcp extension install`, then log out and in";
    let dir = extension::install_dir(
        probe.env("XDG_DATA_HOME").as_deref(),
        probe.env("HOME").as_deref(),
    )
    .ok();
    let installed = match &dir {
        Some(dir) => {
            let metadata = probe.read_file(&dir.join("metadata.json"));
            let js = probe.read_file(&dir.join("extension.js"));
            if metadata.is_none() && js.is_none() {
                Installed::Missing
            } else {
                extension::judge(
                    metadata.as_deref(),
                    js.as_deref(),
                    &dir.display().to_string(),
                )
            }
        }
        None => Installed::Missing,
    };
    let running = session.and_then(|s| s.extension.as_ref());
    let embedded = extension::embedded_version();
    match (&installed, running) {
        (Installed::Foreign { reason }, _) => Check::warn(NAME, reason.clone(), LIVE_ONLY),
        (Installed::Missing, Some(r)) if r.active => {
            Check::ok(NAME, "running (installed outside your data folder)")
        }
        (Installed::Missing, _) => Check::warn(
            NAME,
            format!("{EXTENSION_UUID} is not installed in your data folder"),
            INSTALL,
        ),
        (
            Installed::Ours {
                version,
                current: false,
            },
            _,
        ) => Check::warn(
            NAME,
            format!(
                "installed version {} differs from this program's version {embedded}",
                version.map_or("unknown".to_owned(), |v| v.to_string())
            ),
            "run `gnome-desktop-mcp extension install` to update it, then log out and in",
        ),
        (Installed::Ours { .. }, None) => Check::ok(
            NAME,
            format!("installed, version {embedded}; the Shell could not be asked if it runs"),
        ),
        (Installed::Ours { .. }, Some(r)) if !r.known => Check::warn(
            NAME,
            "installed, but the running Shell does not know it yet",
            "log out and in, then run `gnome-desktop-mcp extension install` to enable it",
        ),
        (Installed::Ours { .. }, Some(r)) if r.extensions_off => Check::warn(
            NAME,
            "installed, but all extensions are switched off in GNOME",
            "switch extensions on again in GNOME to use live mode",
        ),
        (Installed::Ours { .. }, Some(r)) if !r.enabled => Check::warn(
            NAME,
            "installed, but not enabled",
            &format!(
                "run `gnome-desktop-mcp extension install` or `gnome-extensions enable {EXTENSION_UUID}`"
            ),
        ),
        (Installed::Ours { .. }, Some(r)) if !r.active => Check::warn(
            NAME,
            "enabled, but it does not run (it may need a log out and in)",
            "look at `journalctl --user -b | grep -i desktop-mcp`",
        ),
        (Installed::Ours { .. }, Some(r)) if r.version != Some(embedded) => Check::warn(
            NAME,
            format!(
                "the running extension has version {}, the installed one {embedded}",
                r.version.map_or("unknown".to_owned(), |v| v.to_string())
            ),
            "log out and in to load the installed version",
        ),
        (Installed::Ours { .. }, Some(_)) => Check::ok(
            NAME,
            format!("installed, enabled and running, version {embedded}"),
        ),
    }
}

fn check_live_accessibility(session: Option<&SessionFacts>) -> Check {
    const NAME: &str = "live:accessibility";
    match session.and_then(|s| s.accessibility) {
        Some(true) => Check::ok(NAME, "accessibility is on in the session"),
        Some(false) => Check::warn(
            NAME,
            "accessibility is off in the session",
            "ui_find and element targets fail on a live desktop; screenshots and input work. This server never turns it on; do it yourself if you want elements",
        ),
        None => Check::warn(NAME, "the session was not asked", LIVE_ONLY),
    }
}

/// The real machine.
pub struct SystemProbe {
    /// Whether the session bus of the environment may be asked. Tests that must not reach
    /// a session turn it off.
    pub ask_session: bool,
}

impl SystemProbe {
    /// The machine as it is: the session bus of the environment is asked, read-only.
    pub const fn new() -> Self {
        Self { ask_session: true }
    }

    /// Never asks the session bus, whatever the environment says.
    pub const fn without_session() -> Self {
        Self { ask_session: false }
    }
}

impl Default for SystemProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl Probe for SystemProbe {
    fn find_in_path(&self, program: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|dir| dir.join(program))
            .find(|p| p.is_file())
    }

    fn path_exists(&self, path: &Path) -> bool {
        path.exists()
    }

    fn env(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }

    fn run(&self, program: &Path, args: &[&str]) -> Result<String, String> {
        run_with_timeout(program, args, TIMEOUT)
    }

    fn system_bus_name_has_owner(&self, name: &str) -> Result<bool, String> {
        let name = name.to_owned();
        let (tx, rx) = mpsc::channel();
        // zbus has no per-call timeout, so the call runs on a thread we can abandon.
        thread::spawn(move || {
            let result = zbus::block_on(async {
                let conn = zbus::Connection::system()
                    .await
                    .map_err(|e| e.to_string())?;
                let proxy = zbus::fdo::DBusProxy::new(&conn)
                    .await
                    .map_err(|e| e.to_string())?;
                let name = zbus::names::BusName::try_from(name).map_err(|e| e.to_string())?;
                proxy.name_has_owner(name).await.map_err(|e| e.to_string())
            });
            let _ = tx.send(result);
        });
        rx.recv_timeout(TIMEOUT)
            .map_err(|_| format!("timed out after {}s", TIMEOUT.as_secs()))?
    }

    fn read_file(&self, path: &Path) -> Option<String> {
        std::fs::read_to_string(path).ok()
    }

    fn session(&self) -> Option<SessionFacts> {
        if !self.ask_session {
            return None;
        }
        // Only the variable: a guess at `$XDG_RUNTIME_DIR/bus` is not made here.
        let address = std::env::var("DBUS_SESSION_BUS_ADDRESS")
            .ok()
            .filter(|a| !a.is_empty())?;
        let (tx, rx) = mpsc::channel();
        // Every call has its own timeout, but the thread can still be abandoned.
        thread::spawn(move || {
            let facts = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .ok()
                .map(|rt| rt.block_on(read_session(&address)));
            let _ = tx.send(facts);
        });
        Some(
            rx.recv_timeout(TIMEOUT * 4)
                .ok()
                .flatten()
                .unwrap_or_default(),
        )
    }
}

/// Reads, never writes: a property, a dictionary and a name owner.
async fn read_session(address: &str) -> SessionFacts {
    let accessibility = async {
        let conn = zbus::connection::Builder::address(address)
            .build()
            .await
            .ok()?;
        crate::shell::accessibility_enabled(&conn).await.ok()
    };
    let (shell_version, extension, helper_on_bus, accessibility) = tokio::join!(
        extension::shell_version(address),
        extension::running(address),
        extension::helper_on_bus(address),
        accessibility,
    );
    SessionFacts {
        shell_version,
        extension,
        helper_on_bus,
        accessibility,
    }
}

fn run_with_timeout(program: &Path, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let reader = thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout.read_to_string(&mut out);
        out
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait().map_err(|e| e.to_string())? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("timed out after {}s", timeout.as_secs()));
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    };
    let out = reader.join().unwrap_or_default();
    if status.success() {
        Ok(out)
    } else {
        Err(format!("exited with {status}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// A machine described by plain data.
    #[derive(Default)]
    struct FakeProbe {
        programs: HashMap<String, PathBuf>,
        files: Vec<PathBuf>,
        env: HashMap<String, String>,
        outputs: HashMap<String, Result<String, String>>,
        logind: Option<Result<bool, String>>,
        contents: HashMap<PathBuf, String>,
        session: Option<SessionFacts>,
    }

    const EXT_DIR: &str =
        "/home/u/.local/share/gnome-shell/extensions/gnome-desktop-mcp@dusansimic.dev";

    impl FakeProbe {
        /// A machine where every check passes.
        fn healthy() -> Self {
            let mut p = Self::default();
            for prog in ["gnome-shell", "dbus-daemon", "gst-inspect-1.0"] {
                p.programs
                    .insert(prog.into(), PathBuf::from("/usr/bin").join(prog));
            }
            p.files.push("/usr/libexec/at-spi-bus-launcher".into());
            p.files.push("/usr/libexec/at-spi2-registryd".into());
            p.files.push("/run/user/1000/pipewire-0".into());
            p.files.push(
                format!(
                    "/home/u/.local/share/gnome-shell/extensions/{EXTENSION_UUID}/metadata.json"
                )
                .into(),
            );
            p.env
                .insert("XDG_RUNTIME_DIR".into(), "/run/user/1000".into());
            p.env.insert("HOME".into(), "/home/u".into());
            p.outputs.insert(
                "gnome-shell --version".into(),
                Ok("GNOME Shell 50.6\n".into()),
            );
            for e in GST_ELEMENTS {
                p.outputs
                    .insert(format!("gst-inspect-1.0 --exists {e}"), Ok(String::new()));
            }
            p.logind = Some(Ok(true));
            p.env.insert("XDG_SESSION_TYPE".into(), "wayland".into());
            p.contents.insert(
                format!("{EXT_DIR}/metadata.json").into(),
                crate::shell::EXTENSION_METADATA.into(),
            );
            p.contents.insert(
                format!("{EXT_DIR}/extension.js").into(),
                crate::shell::EXTENSION_JS.into(),
            );
            p.session = Some(SessionFacts {
                shell_version: Some("50.6".into()),
                extension: Some(Running {
                    known: true,
                    enabled: true,
                    active: true,
                    version: Some(extension::embedded_version()),
                    extensions_off: false,
                }),
                helper_on_bus: Some(true),
                accessibility: Some(true),
            });
            p
        }
    }

    impl Probe for FakeProbe {
        fn find_in_path(&self, program: &str) -> Option<PathBuf> {
            self.programs.get(program).cloned()
        }
        fn path_exists(&self, path: &Path) -> bool {
            self.files.iter().any(|f| f == path)
        }
        fn env(&self, key: &str) -> Option<String> {
            self.env.get(key).cloned()
        }
        fn run(&self, program: &Path, args: &[&str]) -> Result<String, String> {
            let name = program.file_name().unwrap().to_string_lossy();
            let key = format!("{name} {}", args.join(" "));
            self.outputs
                .get(&key)
                .cloned()
                .unwrap_or(Err("no such output".into()))
        }
        fn system_bus_name_has_owner(&self, _: &str) -> Result<bool, String> {
            self.logind.clone().unwrap_or(Err("no bus".into()))
        }
        fn read_file(&self, path: &Path) -> Option<String> {
            self.contents.get(path).cloned()
        }
        fn session(&self) -> Option<SessionFacts> {
            self.session.clone()
        }
    }

    fn status_of(report: &Report, name: &str) -> Status {
        report
            .checks
            .iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no check {name}"))
            .status
    }

    #[test]
    fn parses_shell_versions() {
        assert_eq!(parse_shell_major("GNOME Shell 50.6\n"), Some(50));
        assert_eq!(parse_shell_major("GNOME Shell 51.alpha"), Some(51));
        assert_eq!(parse_shell_major("GNOME Shell 49"), Some(49));
        assert_eq!(parse_shell_major("garbage"), None);
        assert_eq!(parse_shell_major(""), None);
    }

    #[test]
    fn healthy_machine_passes_everything() {
        let report = run(&FakeProbe::healthy());
        assert!(report.ok());
        assert!(
            report.checks.iter().all(|c| c.status == Status::Ok),
            "{}",
            report.to_text()
        );
    }

    #[test]
    fn other_shell_major_only_warns() {
        let mut p = FakeProbe::healthy();
        p.outputs.insert(
            "gnome-shell --version".into(),
            Ok("GNOME Shell 51.1".into()),
        );
        let report = run(&p);
        assert_eq!(status_of(&report, "gnome-shell"), Status::Warn);
        assert!(report.ok());
    }

    #[test]
    fn unreadable_shell_version_warns() {
        let mut p = FakeProbe::healthy();
        p.outputs
            .insert("gnome-shell --version".into(), Ok("???".into()));
        assert_eq!(status_of(&run(&p), "gnome-shell"), Status::Warn);
    }

    #[test]
    fn missing_shell_fails() {
        let mut p = FakeProbe::healthy();
        p.programs.remove("gnome-shell");
        let report = run(&p);
        assert_eq!(status_of(&report, "gnome-shell"), Status::Fail);
        assert!(!report.ok());
    }

    #[test]
    fn shell_that_cannot_run_fails() {
        let mut p = FakeProbe::healthy();
        p.outputs
            .insert("gnome-shell --version".into(), Err("timed out".into()));
        assert_eq!(status_of(&run(&p), "gnome-shell"), Status::Fail);
    }

    #[test]
    fn missing_dbus_daemon_fails() {
        let mut p = FakeProbe::healthy();
        p.programs.remove("dbus-daemon");
        assert_eq!(status_of(&run(&p), "dbus-daemon"), Status::Fail);
    }

    #[test]
    fn atspi_is_found_in_any_known_directory() {
        let mut p = FakeProbe::healthy();
        p.files.retain(|f| !f.ends_with("at-spi2-registryd"));
        assert_eq!(status_of(&run(&p), "at-spi2-registryd"), Status::Fail);
        p.files
            .push("/usr/lib/at-spi2-core/at-spi2-registryd".into());
        assert_eq!(status_of(&run(&p), "at-spi2-registryd"), Status::Ok);
    }

    #[test]
    fn pipewire_needs_runtime_dir_and_socket() {
        let mut p = FakeProbe::healthy();
        p.files.retain(|f| !f.ends_with("pipewire-0"));
        assert_eq!(status_of(&run(&p), "pipewire"), Status::Fail);
        let mut p = FakeProbe::healthy();
        p.env.remove("XDG_RUNTIME_DIR");
        assert_eq!(status_of(&run(&p), "pipewire"), Status::Fail);
    }

    #[test]
    fn missing_gst_element_fails_only_that_element() {
        let mut p = FakeProbe::healthy();
        p.outputs.insert(
            "gst-inspect-1.0 --exists vp8enc".into(),
            Err("exited with 1".into()),
        );
        let report = run(&p);
        assert_eq!(status_of(&report, "gst:vp8enc"), Status::Fail);
        assert_eq!(status_of(&report, "gst:webmmux"), Status::Ok);
        assert!(!report.ok());
    }

    #[test]
    fn missing_gst_inspect_fails_every_element() {
        let mut p = FakeProbe::healthy();
        p.programs.remove("gst-inspect-1.0");
        let report = run(&p);
        assert!(
            report
                .checks
                .iter()
                .filter(|c| c.name.starts_with("gst:"))
                .all(|c| c.status == Status::Fail)
        );
    }

    #[test]
    fn logind_states() {
        let mut p = FakeProbe::healthy();
        p.logind = Some(Ok(false));
        assert_eq!(status_of(&run(&p), "logind"), Status::Fail);
        p.logind = Some(Err("timed out".into()));
        assert_eq!(status_of(&run(&p), "logind"), Status::Fail);
    }

    #[test]
    fn extension_is_optional_and_found_in_system_dirs() {
        let mut p = FakeProbe::healthy();
        p.files
            .retain(|f| !f.to_string_lossy().contains("extensions"));
        let report = run(&p);
        assert_eq!(status_of(&report, "extension"), Status::Warn);
        assert!(report.ok());
        p.files.push(
            format!("/usr/share/gnome-shell/extensions/{EXTENSION_UUID}/metadata.json").into(),
        );
        assert_eq!(status_of(&run(&p), "extension"), Status::Ok);
    }

    #[test]
    fn extension_honours_xdg_data_home() {
        let mut p = FakeProbe::healthy();
        p.files
            .retain(|f| !f.to_string_lossy().contains("extensions"));
        p.env.insert("XDG_DATA_HOME".into(), "/data".into());
        p.files
            .push(format!("/data/gnome-shell/extensions/{EXTENSION_UUID}/metadata.json").into());
        assert_eq!(status_of(&run(&p), "extension"), Status::Ok);
    }

    fn live_checks(p: &FakeProbe) -> Vec<Check> {
        run(p)
            .checks
            .into_iter()
            .filter(|c| c.name.starts_with("live:"))
            .collect()
    }

    #[test]
    fn a_healthy_session_passes_every_live_check() {
        let checks = live_checks(&FakeProbe::healthy());
        let names: Vec<_> = checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "live:session",
                "live:shell",
                "live:extension",
                "live:accessibility"
            ]
        );
        assert!(checks.iter().all(|c| c.status == Status::Ok), "{checks:#?}");
    }

    #[test]
    fn live_checks_only_warn_and_never_fail_the_report() {
        // No session at all: a server on a headless machine or in CI.
        let mut p = FakeProbe::healthy();
        p.session = None;
        p.env.remove("XDG_SESSION_TYPE");
        p.contents.clear();
        let report = run(&p);
        assert!(report.ok());
        for check in live_checks(&p) {
            assert_eq!(check.status, Status::Warn, "{check:?}");
            assert!(check.hint.is_some());
        }
    }

    #[test]
    fn the_session_type_must_be_wayland() {
        let mut p = FakeProbe::healthy();
        p.env.insert("XDG_SESSION_TYPE".into(), "x11".into());
        assert_eq!(status_of(&run(&p), "live:session"), Status::Warn);
    }

    #[test]
    fn an_untested_running_shell_warns() {
        let mut p = FakeProbe::healthy();
        p.session.as_mut().unwrap().shell_version = Some("49.1".into());
        assert_eq!(status_of(&run(&p), "live:shell"), Status::Warn);
        p.session.as_mut().unwrap().shell_version = None;
        assert_eq!(status_of(&run(&p), "live:shell"), Status::Warn);
    }

    #[test]
    fn the_extension_states_have_each_a_message_and_a_hint() {
        let ext = |p: &FakeProbe| {
            live_checks(p)
                .into_iter()
                .find(|c| c.name == "live:extension")
                .unwrap()
        };
        // Running, but not from our folder: a system-wide install is fine.
        let mut p = FakeProbe::healthy();
        p.contents.clear();
        assert_eq!(ext(&p).status, Status::Ok);
        p.session.as_mut().unwrap().extension = None;
        assert!(ext(&p).message.contains("not installed"));
        assert!(ext(&p).hint.unwrap().contains("extension install"));

        let mut p = FakeProbe::healthy();
        p.contents
            .insert(format!("{EXT_DIR}/extension.js").into(), "// old".into());
        assert!(ext(&p).message.contains("differs"));

        let mut p = FakeProbe::healthy();
        p.session
            .as_mut()
            .unwrap()
            .extension
            .as_mut()
            .unwrap()
            .known = false;
        assert!(ext(&p).message.contains("does not know"));

        let mut p = FakeProbe::healthy();
        p.session
            .as_mut()
            .unwrap()
            .extension
            .as_mut()
            .unwrap()
            .enabled = false;
        assert!(ext(&p).message.contains("not enabled"));

        let mut p = FakeProbe::healthy();
        p.session
            .as_mut()
            .unwrap()
            .extension
            .as_mut()
            .unwrap()
            .active = false;
        assert!(ext(&p).message.contains("does not run"));

        let mut p = FakeProbe::healthy();
        p.session
            .as_mut()
            .unwrap()
            .extension
            .as_mut()
            .unwrap()
            .version = Some(0);
        assert!(ext(&p).message.contains("running extension has version 0"));

        // Another extension in our folder is reported, and nothing more.
        let mut p = FakeProbe::healthy();
        p.contents.insert(
            format!("{EXT_DIR}/metadata.json").into(),
            r#"{"uuid":"x@y"}"#.into(),
        );
        assert_eq!(ext(&p).status, Status::Warn);
    }

    #[test]
    fn accessibility_off_is_a_warning_with_the_consequence() {
        let mut p = FakeProbe::healthy();
        p.session.as_mut().unwrap().accessibility = Some(false);
        let report = run(&p);
        assert!(report.ok());
        let check = report
            .checks
            .iter()
            .find(|c| c.name == "live:accessibility")
            .unwrap();
        assert_eq!(check.status, Status::Warn);
        assert!(check.hint.as_ref().unwrap().contains("never turns it on"));
    }

    #[test]
    fn text_has_one_line_per_check_with_hint() {
        let mut p = FakeProbe::healthy();
        p.programs.remove("dbus-daemon");
        let report = run(&p);
        let text = report.to_text();
        assert_eq!(text.lines().count(), report.checks.len());
        let line = text.lines().find(|l| l.contains("dbus-daemon")).unwrap();
        assert!(line.starts_with("fail") && line.contains("hint:"));
    }

    #[test]
    fn json_lists_status_and_overall_result() {
        let mut p = FakeProbe::healthy();
        p.programs.remove("dbus-daemon");
        let value: serde_json::Value = serde_json::from_str(&run(&p).to_json()).unwrap();
        assert_eq!(value["ok"], false);
        let check = value["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "dbus-daemon")
            .unwrap();
        assert_eq!(check["status"], "fail");
        assert!(check["hint"].is_string());
    }

    #[test]
    fn timeout_kills_a_slow_program() {
        let start = Instant::now();
        let result = run_with_timeout(Path::new("/bin/sleep"), &["30"], Duration::from_millis(200));
        assert!(result.unwrap_err().contains("timed out"));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn run_returns_stdout_and_reports_failure() {
        let out = run_with_timeout(Path::new("/bin/echo"), &["hi"], Duration::from_secs(5));
        assert_eq!(out.unwrap().trim(), "hi");
        assert!(run_with_timeout(Path::new("/bin/false"), &[], Duration::from_secs(5)).is_err());
    }
}
