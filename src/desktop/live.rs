//! A live desktop: the session of the user, which the server was started in. Nothing is
//! started here and nothing is removed. After connecting, a live desktop works like an
//! isolated one; only how it starts, how applications are launched and how it ends differ.
//!
//! What a live desktop leaves alone on purpose: the settings (nothing is written), the
//! overview (hidden only if it is showing), hot corners, the keyboard layouts, the
//! clipboard (see [`crate::input::clipboard`]), the accessibility switch, and every
//! application of the user. Applications that the agent starts belong to the session from
//! then on: they run in a session of their own and go on when the server ends.

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::os::unix::fs::DirBuilderExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;

use zbus::Connection;

use super::procs::Procs;
use super::{AppState, Launched, apps, check_env, random_token};
use crate::error::{CALL_TIMEOUT, Error, Result, within};
use crate::shell::{self, BUS_NAME as EXTENSION_BUS_NAME};

/// Where a live desktop is, and the environment its applications get.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveTarget {
    bus_address: String,
    env: BTreeMap<String, String>,
}

/// The address of the session bus: the variable, or the place where the user's service
/// manager puts it.
pub fn session_bus_address(address: Option<&str>, runtime_dir: Option<&str>) -> Result<String> {
    match (address.filter(|a| !a.is_empty()), runtime_dir.filter(|d| !d.is_empty())) {
        (Some(address), _) => Ok(address.to_owned()),
        (None, Some(dir)) => Ok(format!("unix:path={dir}/bus")),
        (None, None) => Err(Error::StartupFailed(
            "this server was not started in a graphical session: DBUS_SESSION_BUS_ADDRESS and XDG_RUNTIME_DIR are not set. Start it from a terminal or a launcher of the session you want to control.".into(),
        )),
    }
}

impl LiveTarget {
    /// A target on a given bus, with the environment for applications started on it. A
    /// test points this at a Shell that it started itself.
    pub fn new(bus_address: impl Into<String>, env: BTreeMap<String, String>) -> Self {
        Self {
            bus_address: bus_address.into(),
            env,
        }
    }

    /// The session this process runs in: its environment says where the bus is, and its
    /// environment is what applications get.
    pub fn from_env() -> Result<Self> {
        let env: BTreeMap<String, String> = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
            .collect();
        let bus_address = session_bus_address(
            env.get("DBUS_SESSION_BUS_ADDRESS").map(String::as_str),
            env.get("XDG_RUNTIME_DIR").map(String::as_str),
        )?;
        Ok(Self::new(bus_address, env))
    }

    pub fn bus_address(&self) -> &str {
        &self.bus_address
    }

    pub fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    fn runtime_dir(&self) -> PathBuf {
        self.env
            .get("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_default()
    }

    /// The folder for the logs of applications that the agent starts. It is not removed:
    /// the applications go on running after the desktop is closed, and write to it.
    fn log_dir(&self, token: &str) -> PathBuf {
        let state = match (self.env.get("XDG_STATE_HOME"), self.env.get("HOME")) {
            (Some(dir), _) if !dir.is_empty() => PathBuf::from(dir),
            (_, Some(home)) if !home.is_empty() => Path::new(home).join(".local/state"),
            _ => std::env::temp_dir(),
        };
        state
            .join("gnome-desktop-mcp")
            .join(format!("live-{token}"))
    }
}

/// The session buses that have a live desktop, so there is one per session at most. Two
/// would fight for the same pointer and keyboard.
static ATTACHED: Mutex<Option<HashSet<String>>> = Mutex::new(None);

struct Slot(String);

impl Slot {
    fn acquire(bus_address: &str) -> Result<Self> {
        let mut attached = ATTACHED.lock().expect("attached lock");
        if attached
            .get_or_insert_with(HashSet::new)
            .insert(bus_address.to_owned())
        {
            Ok(Self(bus_address.to_owned()))
        } else {
            Err(Error::LiveAlreadyOpen)
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(attached) = ATTACHED.lock().expect("attached lock").as_mut() {
            attached.remove(&self.0);
        }
    }
}

pub(super) struct Live {
    target: LiveTarget,
    logs: PathBuf,
    runtime: PathBuf,
    procs: Procs,
    _slot: Slot,
}

impl Live {
    /// Connects to the session bus and checks that there is a Shell with the helper
    /// extension, and that the screen is not locked. Changes nothing.
    pub(super) async fn attach(target: LiveTarget) -> Result<(Self, Connection)> {
        let slot = Slot::acquire(target.bus_address())?;
        let conn = within("connect to the session bus", CALL_TIMEOUT, async {
            zbus::connection::Builder::address(target.bus_address())
                .build()
                .await
                .map_err(|e| {
                    Error::StartupFailed(format!(
                        "cannot connect to the session bus at {}: {e}",
                        target.bus_address()
                    ))
                })
        })
        .await?;
        // Asked first, because a locked screen is the usual reason for a refusal, and the
        // answer is plainer than what Mutter says.
        match shell::screen_locked(&conn).await {
            Ok(false) => {}
            Ok(true) => return Err(Error::DesktopLocked),
            Err(e) => {
                return Err(Error::StartupFailed(format!(
                    "the session bus has no GNOME Shell ({e}). Live mode needs a GNOME session."
                )));
            }
        }
        if !matches!(shell::extension_running(&conn).await, Ok(true)) {
            return Err(Error::StartupFailed(format!(
                "the helper extension is not running in this session ({EXTENSION_BUS_NAME} is not on the bus). Run `gnome-desktop-mcp extension install`, log out and in, and run `gnome-desktop-mcp doctor` to check it."
            )));
        }
        let logs = target.log_dir(&random_token()?);
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&logs)
            .map_err(|e| Error::StartupFailed(format!("cannot create {}: {e}", logs.display())))?;
        let live = Self {
            runtime: target.runtime_dir(),
            target,
            logs,
            procs: Procs::default(),
            _slot: slot,
        };
        Ok((live, conn))
    }

    pub(super) fn target(&self) -> &LiveTarget {
        &self.target
    }

    pub(super) fn logs(&self) -> &Path {
        &self.logs
    }

    pub(super) fn runtime_dir(&self) -> &Path {
        &self.runtime
    }

    /// Starts a program in the session, with the environment of the session. It gets a
    /// session of its own (`setsid`), so it does not end with the server, with the
    /// terminal the server runs in, or with the group of the server.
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
        let log_path = self.procs.next_log(&self.logs);
        let log = File::create(&log_path)?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .env_clear()
            .envs(&self.target.env)
            .envs(env.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        // SAFETY: `setsid` is async-signal-safe and touches no memory of the parent, which
        // is all that may run between `fork` and `exec`.
        unsafe {
            cmd.pre_exec(|| {
                rustix::process::setsid()
                    .map(drop)
                    .map_err(std::io::Error::from)
            });
        }
        let child = cmd
            .spawn()
            .map_err(|e| Error::LaunchFailed(format!("start {program}: {e}")))?;
        let pid = self.procs.add(child);
        Ok(Launched { pid, log: log_path })
    }

    pub(super) fn app_state(&self, pid: u32) -> Option<AppState> {
        self.procs.state(pid)
    }

    /// The environment of programs started on this desktop.
    pub(super) fn app_env(&self) -> BTreeMap<String, String> {
        self.target.env.clone()
    }

    pub(super) fn data_dirs(&self) -> Vec<PathBuf> {
        apps::data_dirs(
            self.target.env.get("XDG_DATA_HOME").map(String::as_str),
            self.target.env.get("XDG_DATA_DIRS").map(String::as_str),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_bus_is_in_the_variable_or_where_the_service_manager_puts_it() {
        assert_eq!(
            session_bus_address(Some("unix:path=/x/bus"), Some("/run/user/1")).unwrap(),
            "unix:path=/x/bus"
        );
        assert_eq!(
            session_bus_address(None, Some("/run/user/1000")).unwrap(),
            "unix:path=/run/user/1000/bus"
        );
        assert_eq!(
            session_bus_address(Some(""), Some("/run/user/1000")).unwrap(),
            "unix:path=/run/user/1000/bus"
        );
        let e = session_bus_address(None, None).unwrap_err();
        assert_eq!(e.code(), "startup_failed");
        assert!(e.to_string().contains("graphical session"));
    }

    fn target(vars: &[(&str, &str)]) -> LiveTarget {
        LiveTarget::new(
            "unix:path=/b",
            vars.iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        )
    }

    #[test]
    fn logs_go_to_the_state_dir_of_the_user() {
        let t = target(&[("XDG_STATE_HOME", "/s"), ("HOME", "/h")]);
        assert_eq!(t.log_dir("ab"), Path::new("/s/gnome-desktop-mcp/live-ab"));
        let t = target(&[("HOME", "/h")]);
        assert_eq!(
            t.log_dir("ab"),
            Path::new("/h/.local/state/gnome-desktop-mcp/live-ab")
        );
        let t = target(&[]);
        assert!(t.log_dir("ab").starts_with(std::env::temp_dir()));
    }

    #[test]
    fn a_session_has_one_live_desktop_at_a_time() {
        let first = Slot::acquire("unix:path=/test/one").unwrap();
        assert_eq!(
            Slot::acquire("unix:path=/test/one").err().unwrap().code(),
            "live_already_open"
        );
        // Another session is another slot.
        let other = Slot::acquire("unix:path=/test/two").unwrap();
        drop(first);
        assert!(Slot::acquire("unix:path=/test/one").is_ok());
        drop(other);
    }

    #[test]
    fn the_runtime_dir_comes_from_the_environment() {
        assert_eq!(
            target(&[("XDG_RUNTIME_DIR", "/run/user/7")]).runtime_dir(),
            Path::new("/run/user/7")
        );
        assert_eq!(target(&[]).runtime_dir(), Path::new(""));
    }
}
