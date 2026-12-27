//! A desktop the agent can drive. [`Desktop::open_isolated`] starts a private headless
//! GNOME Shell. [`Desktop::open_live`] attaches to the session of the user instead.
//! Everything after connecting works on any session bus.

mod apps;
mod catch_up;
mod config;
mod elements;
mod isolated;
mod live;
mod procs;
pub mod registry;
pub mod wait;
mod watchdog;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zbus::Connection;

use crate::capture::Capture;
use crate::capture::record::{RecordOptions, Recording, RecordingInfo, RecordingStarted};
pub use config::{DesktopOptions, check_env};
pub use elements::{Aimed, Clicked, Spot};
use isolated::Isolated;
pub(crate) use isolated::{random_id, random_token};
use live::Live;
pub use live::{LiveTarget, session_bus_address};
pub use registry::{Closable, Lease, LivePolicy, Opened, Registry};
pub use wait::{Condition, Waited};

use crate::error::{CALL_TIMEOUT, Error, Result, within};
use crate::input::{ClipboardPolicy, Input, WarmUp};
use crate::mutter::{Monitor, MonitorStream, MutterSession};
use crate::shell::{ShellClient, Window, window_at};
use crate::ui::Ui;

/// How long [`Desktop::launch_app`] waits for the window of a new application.
pub const APP_WINDOW_WAIT: Duration = Duration::from_secs(5);
/// How often it looks.
const APP_WINDOW_POLL: Duration = Duration::from_millis(100);

/// An application started on the desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launched {
    pub pid: u32,
    /// Everything the application printed.
    pub log: PathBuf,
}

/// Whether a program that was started is still running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppState {
    Running,
    /// `code` is `None` when a signal ended it.
    Exited {
        code: Option<i32>,
    },
}

/// What to start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppTarget {
    /// A desktop file id such as `org.gnome.TextEditor`.
    Id(String),
    /// A program and its arguments.
    Command(Vec<String>),
}

/// An application that was started, and the window it opened if one appeared in time.
#[derive(Debug, Clone)]
pub struct AppLaunch {
    pub pid: u32,
    pub log: PathBuf,
    pub window: Option<Window>,
    /// How the process we started is doing. A launcher that forks may have ended already.
    pub state: AppState,
}

/// What a desktop leaves for the caller when it closes.
#[derive(Debug, Clone, Default)]
pub struct CloseReport {
    /// Recordings that nobody collected with `record_stop`, with their files. Those that
    /// were still running are finished.
    pub recordings: Vec<RecordingInfo>,
}

#[derive(Debug, Clone)]
pub struct Status {
    pub monitors: Vec<Monitor>,
    /// From bottom to top.
    pub windows: Vec<Window>,
    pub pointer: (i32, i32),
    pub recordings: Vec<RecordingInfo>,
    /// Why the monitors are not those the desktop was opened with, if they changed. Input
    /// and screenshots fail with `monitors_changed` until the desktop is opened again.
    pub monitors_changed: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PointerInfo {
    pub x: i32,
    pub y: i32,
    /// The window on top at the pointer.
    pub window: Option<Window>,
}

/// What a desktop runs on. It decides how programs are started and what closing removes.
enum Backend {
    /// Our own Shell, with its own buses and files. Closing removes all of it.
    Isolated(Isolated),
    /// The session of the user. Closing releases what we hold and nothing else.
    Live(Live),
}

pub struct Desktop {
    // Declared in the order they must go: the session first, the processes last.
    capture: Capture,
    input: Input,
    ui: Ui,
    conn: Connection,
    backend: Backend,
}

/// A live desktop gets no warm-up. The first key events after a start are lost only when
/// the Shell has no keyboard at all, which is the case of a headless Shell that nothing has
/// typed into. A real session has a keyboard, and a key press for a warm-up could reach
/// the programs of the user. Measured on a Shell that already had a virtual keyboard: 10 of
/// 10 runs typed 184 characters whole without any warm-up.
const LIVE_WARM_UP: WarmUp = WarmUp::None;

impl Desktop {
    /// Starts a private headless desktop. At most four can be open per process.
    /// If this fails, nothing is left behind.
    pub async fn open_isolated(options: DesktopOptions) -> Result<Self> {
        let (isolated, conn) = Isolated::start(&options).await?;
        match connect(&conn, Mode::Isolated).await {
            Ok((input, capture)) => {
                let token = random_token()?;
                let ui = Ui::new(conn.clone(), input.shell().clone(), token);
                Ok(Self {
                    capture,
                    input,
                    ui,
                    conn,
                    backend: Backend::Isolated(isolated),
                })
            }
            Err(e) => Err(isolated.startup_error(e)),
        }
    }

    /// Attaches to the desktop of the user. It checks first (read-only) that the screen is
    /// not locked and that the helper extension runs. If this fails, nothing is changed.
    /// At most one live desktop can be open per session.
    pub async fn open_live(target: LiveTarget) -> Result<Self> {
        let (live, conn) = Live::attach(target).await?;
        let (input, capture) = match connect(&conn, Mode::Live).await {
            Ok(connected) => connected,
            // The session ended while it opened. The lock screen is the usual reason.
            Err(Error::SessionEnded) => {
                return Err(match crate::shell::screen_locked(&conn).await {
                    Ok(true) => Error::DesktopLocked,
                    _ => Error::SessionEnded,
                });
            }
            Err(e) => return Err(e),
        };
        let token = random_token()?;
        let ui = Ui::new(conn.clone(), input.shell().clone(), token);
        Ok(Self {
            capture,
            input,
            ui,
            conn,
            backend: Backend::Live(live),
        })
    }

    pub fn is_live(&self) -> bool {
        matches!(self.backend, Backend::Live(_))
    }

    /// Whether the session has accessibility on, which finding elements needs. Isolated
    /// desktops always have it. A live desktop is never changed: if it is off, this fails
    /// with `accessibility_off`, and screenshots and input still work.
    pub async fn ensure_accessibility(&self) -> Result<()> {
        if !self.is_live() {
            return Ok(());
        }
        if crate::shell::accessibility_enabled(&self.conn).await? {
            Ok(())
        } else {
            Err(Error::AccessibilityOff(
                "the session has toolkit accessibility switched off".into(),
            ))
        }
    }

    /// Tells why a call failed on a live desktop, when the reason is the lock screen.
    /// Otherwise gives the error back. Only reads state.
    pub async fn explain(&self, error: Error) -> Error {
        if !self.is_live() || !may_be_refusal(&error) {
            return error;
        }
        match crate::shell::screen_locked(&self.conn).await {
            Ok(true) => Error::DesktopLocked,
            _ => error,
        }
    }

    /// The error for a call on a desktop that has ended. For a live desktop it says that
    /// GNOME ended the session, or that the screen is locked.
    pub async fn closed_error(&self) -> Error {
        if !self.is_live() {
            return Error::DesktopClosed;
        }
        match crate::shell::screen_locked(&self.conn).await {
            Ok(true) => Error::DesktopLocked,
            _ => Error::SessionEnded,
        }
    }

    pub fn input(&self) -> &Input {
        &self.input
    }

    pub fn shell(&self) -> &ShellClient {
        self.input.shell()
    }

    pub fn monitors(&self) -> &[MonitorStream] {
        self.input.session().monitors()
    }

    /// Converts a pixel of an earlier screenshot to logical desktop pixels.
    pub fn shot_point(&self, shot_id: u64, x: f64, y: f64) -> Result<(f64, f64)> {
        self.capture.shot_point(shot_id, x, y)
    }

    /// Starts recording a monitor to a WebM file.
    pub async fn record_start(&self, options: RecordOptions) -> Result<RecordingStarted> {
        self.capture.record_start(options).await
    }

    /// Ends a recording and returns its file with sample frames.
    pub async fn record_stop(&self, id: &str, samples: usize) -> Result<Recording> {
        self.capture.record_stop(id, samples).await
    }

    pub async fn windows(&self) -> Result<Vec<Window>> {
        self.shell().windows().await
    }

    pub fn is_closed(&self) -> bool {
        self.input.session().is_closed()
    }

    /// Resolves when the desktop ends, for example because the Shell died.
    pub async fn wait_closed(&self) {
        self.input.session().wait_closed().await;
    }

    /// The logical pixel for a point the caller gave: as it is, or, with a `shot_id`, as a
    /// pixel of that screenshot.
    pub fn point(&self, x: f64, y: f64, shot_id: Option<u64>) -> Result<(f64, f64)> {
        match shot_id {
            Some(id) => self.shot_point(id, x, y),
            None => Ok((x, y)),
        }
    }

    /// The recordings that are running or ended without being collected.
    pub async fn recordings(&self) -> Vec<RecordingInfo> {
        self.capture.recordings().await
    }

    /// The pointer and the window under it.
    pub async fn pointer_info(&self) -> Result<PointerInfo> {
        let (x, y) = self.shell().pointer().await?;
        let windows = self.windows().await?;
        let window = window_at(&windows, x, y).cloned();
        Ok(PointerInfo { x, y, window })
    }

    /// Monitors, windows, pointer and recordings in one go.
    pub async fn status(&self) -> Result<Status> {
        let windows = self.windows().await?;
        let pointer = self.shell().pointer().await?;
        Ok(Status {
            monitors: self.monitors().iter().map(|s| s.monitor.clone()).collect(),
            windows,
            pointer,
            recordings: self.recordings().await,
            monitors_changed: self.input.session().layout_change(),
        })
    }

    /// Makes a window the focused one. Returns it as it is afterwards.
    pub async fn activate_window(&self, id: u64) -> Result<Window> {
        if !self.shell().activate_window(id).await? {
            return Err(Error::WindowNotFound(id));
        }
        self.windows()
            .await?
            .into_iter()
            .find(|w| w.id == id)
            .ok_or(Error::WindowNotFound(id))
    }

    /// Starts an application and waits up to [`APP_WINDOW_WAIT`] for its first new window.
    /// No window in time is not an error: `window` is `None`.
    ///
    /// An application by id is started by running the `Exec` line of its desktop file, see
    /// [`apps`]. Its window is found by pid, or by descent from it, or, when the process
    /// ended (a launcher that forked), as the oldest new window.
    pub async fn launch_app(
        &self,
        target: &AppTarget,
        cwd: Option<&Path>,
        env: &[(String, String)],
    ) -> Result<AppLaunch> {
        let (command, entry_cwd) = match target {
            AppTarget::Command(command) => (command.clone(), None),
            AppTarget::Id(id) => {
                let entry = apps::find(id, &self.data_dirs())?;
                (entry.command()?, entry.path.filter(|p| p.is_dir()))
            }
        };
        let before: HashSet<u64> = self.windows().await?.iter().map(|w| w.id).collect();
        let launched = self.launch(&command, cwd.or(entry_cwd.as_deref()), env)?;
        let pid = i32::try_from(launched.pid).unwrap_or(i32::MAX);
        let deadline = Instant::now() + APP_WINDOW_WAIT;
        loop {
            let state = self.app_state(launched.pid).unwrap_or(AppState::Running);
            let windows = self.windows().await?;
            let ended = matches!(state, AppState::Exited { .. });
            let window = apps::pick_new_window(
                &windows,
                &before,
                pid,
                |w| apps::descends_from(w, pid),
                ended,
            );
            // A crash at start will not open a window later; a clean exit may be a launcher.
            let crashed = matches!(state, AppState::Exited { code } if code != Some(0));
            if window.is_some() || crashed || Instant::now() >= deadline {
                return Ok(AppLaunch {
                    pid: launched.pid,
                    log: launched.log,
                    window: window.cloned(),
                    state,
                });
            }
            tokio::time::sleep(APP_WINDOW_POLL).await;
        }
    }

    /// Runs a program on the desktop. Its output goes to a log file.
    pub fn launch(
        &self,
        command: &[String],
        cwd: Option<&Path>,
        env: &[(String, String)],
    ) -> Result<Launched> {
        match &self.backend {
            Backend::Isolated(isolated) => isolated.launch(command, cwd, env),
            Backend::Live(live) => live.launch(command, cwd, env),
        }
    }

    fn app_state(&self, pid: u32) -> Option<AppState> {
        match &self.backend {
            Backend::Isolated(isolated) => isolated.app_state(pid),
            Backend::Live(live) => live.app_state(pid),
        }
    }

    fn data_dirs(&self) -> Vec<PathBuf> {
        match &self.backend {
            Backend::Isolated(isolated) => isolated.data_dirs(),
            Backend::Live(live) => live.data_dirs(),
        }
    }

    /// The environment of the programs on this desktop.
    pub fn app_env(&self) -> BTreeMap<String, String> {
        match &self.backend {
            Backend::Isolated(isolated) => isolated.app_env(),
            Backend::Live(live) => live.app_env(),
        }
    }

    /// Where the logs of launched apps are, and for an isolated desktop those of the Shell
    /// and the buses too.
    pub fn log_dir(&self) -> PathBuf {
        match &self.backend {
            Backend::Isolated(isolated) => isolated.dirs().logs(),
            Backend::Live(live) => live.logs().to_owned(),
        }
    }

    pub fn runtime_dir(&self) -> &Path {
        match &self.backend {
            Backend::Isolated(isolated) => &isolated.dirs().runtime,
            Backend::Live(live) => live.runtime_dir(),
        }
    }

    /// The folder that belongs to the desktop. A live desktop has none of its own: this is
    /// where its logs are.
    pub fn base_dir(&self) -> &Path {
        match &self.backend {
            Backend::Isolated(isolated) => &isolated.dirs().base,
            Backend::Live(live) => live.logs(),
        }
    }

    /// The address of the session bus.
    pub fn bus_address(&self) -> String {
        match &self.backend {
            Backend::Isolated(isolated) => isolated.dirs().bus_address(),
            Backend::Live(live) => live.target().bus_address().to_owned(),
        }
    }

    /// The process of the Shell, if we started it.
    pub fn shell_pid(&self) -> Option<u32> {
        match &self.backend {
            Backend::Isolated(isolated) => isolated.shell_pid(),
            Backend::Live(_) => None,
        }
    }

    /// Finishes the recordings, releases input and ends the session. An isolated desktop
    /// also loses its processes and files; a live one keeps its session, windows, applications
    /// and clipboard as they are. Tells which recordings were not collected.
    pub async fn close(self) -> CloseReport {
        let Desktop {
            capture,
            input,
            ui,
            conn,
            backend,
        } = self;
        // Its connection to the accessibility bus must be gone before the bus is.
        drop(ui);
        let recordings = capture.close().await;
        input.close().await;
        let _ = within("close", CALL_TIMEOUT, async {
            conn.graceful_shutdown().await;
            Ok::<_, crate::error::Error>(())
        })
        .await;
        match backend {
            Backend::Isolated(mut isolated) => {
                // Teardown waits for processes, so keep it off the async threads.
                let _ = tokio::task::spawn_blocking(move || isolated.teardown()).await;
            }
            // Dropping frees the slot. Applications that were started go on.
            Backend::Live(live) => drop(live),
        }
        CloseReport { recordings }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Isolated,
    Live,
}

/// Errors that a refusal of Mutter can look like, as opposed to a mistake of the caller.
fn may_be_refusal(error: &Error) -> bool {
    matches!(
        error,
        Error::Dbus(_)
            | Error::DbusFdo(_)
            | Error::Extension(_)
            | Error::Clipboard(_)
            | Error::Capture(_)
            | Error::Timeout { .. }
    )
}

async fn connect(conn: &Connection, mode: Mode) -> Result<(Input, Capture)> {
    let shell = ShellClient::new(conn).await?;
    let session = MutterSession::new(conn).await?;
    match mode {
        Mode::Isolated => shell.hide_overview().await?,
        // The user may be looking at the overview on purpose; only a showing one is in the
        // way of the windows we want to see.
        Mode::Live => {
            if crate::shell::overview_active(conn).await? {
                shell.hide_overview().await?;
            }
        }
    }
    let (policy, warm_up) = match mode {
        Mode::Isolated => (ClipboardPolicy::Replace, WarmUp::ShiftTap),
        Mode::Live => (ClipboardPolicy::Keep, LIVE_WARM_UP),
    };
    let input = Input::new(session, shell, policy);
    let start = async {
        input.warm_up(warm_up).await?;
        Capture::start(conn, input.session()).await
    };
    if mode == Mode::Isolated {
        let capture = start.await?;
        return Ok((input, capture));
    }
    // GNOME can end a live session while we open it (the user pressed stop, or locked the
    // screen). The stream is then gone: the capture may fail with an error that names no
    // cause, or wait for a stream that never comes. So the end of the session wins.
    let started = tokio::select! {
        started = start => started,
        () = input.session().wait_closed() => Err(Error::SessionEnded),
    };
    match started {
        Ok(capture) => Ok((input, capture)),
        Err(_) if ended_while_opening(input.session()).await => Err(Error::SessionEnded),
        Err(e) => Err(e),
    }
}

/// Whether Mutter ended the session, allowing it a moment to say so.
async fn ended_while_opening(session: &crate::mutter::MutterSession) -> bool {
    tokio::time::timeout(Duration::from_millis(500), session.wait_closed())
        .await
        .is_ok()
}

#[cfg(test)]
mod refusal_tests {
    use super::*;

    #[test]
    fn only_errors_that_a_lock_can_cause_are_looked_at() {
        assert!(may_be_refusal(&Error::Timeout {
            what: "x".into(),
            seconds: 1.0
        }));
        assert!(may_be_refusal(&Error::Capture("x".into())));
        assert!(!may_be_refusal(&Error::InvalidArgument("x".into())));
        assert!(!may_be_refusal(&Error::OutOfBounds { x: 1.0, y: 2.0 }));
        assert!(!may_be_refusal(&Error::LiveNotAllowed));
    }
}
