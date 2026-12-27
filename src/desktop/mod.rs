//! A desktop the agent can drive. [`Desktop::open_isolated`] starts a private headless
//! GNOME Shell; everything after connecting works on any session bus.

mod apps;
mod catch_up;
mod config;
mod elements;
mod isolated;
pub mod registry;
pub mod wait;
mod watchdog;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use zbus::Connection;

use crate::capture::Capture;
use crate::capture::record::{RecordOptions, Recording, RecordingInfo, RecordingStarted};
pub use config::{DesktopOptions, check_env};
pub use elements::{Aimed, Clicked, Spot};
use isolated::Isolated;
pub(crate) use isolated::{random_id, random_token};
pub use registry::{Closable, Lease, Opened, Registry};
pub use wait::{Condition, Waited};

use crate::error::{CALL_TIMEOUT, Error, Result, within};
use crate::input::Input;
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
}

#[derive(Debug, Clone)]
pub struct PointerInfo {
    pub x: i32,
    pub y: i32,
    /// The window on top at the pointer.
    pub window: Option<Window>,
}

pub struct Desktop {
    // Declared in the order they must go: the session first, the processes last.
    capture: Capture,
    input: Input,
    ui: Ui,
    conn: Connection,
    isolated: Isolated,
}

impl Desktop {
    /// Starts a private headless desktop. At most four can be open per process.
    /// If this fails, nothing is left behind.
    pub async fn open_isolated(options: DesktopOptions) -> Result<Self> {
        let (isolated, conn) = Isolated::start(&options).await?;
        match connect(&conn).await {
            Ok((input, capture)) => {
                let token = random_token()?;
                let ui = Ui::new(conn.clone(), input.shell().clone(), token);
                Ok(Self {
                    capture,
                    input,
                    ui,
                    conn,
                    isolated,
                })
            }
            Err(e) => Err(isolated.startup_error(e)),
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
                let entry = apps::find(id, &self.isolated.data_dirs())?;
                (entry.command()?, entry.path.filter(|p| p.is_dir()))
            }
        };
        let before: HashSet<u64> = self.windows().await?.iter().map(|w| w.id).collect();
        let launched = self.launch(&command, cwd.or(entry_cwd.as_deref()), env)?;
        let pid = i32::try_from(launched.pid).unwrap_or(i32::MAX);
        let deadline = Instant::now() + APP_WINDOW_WAIT;
        loop {
            let state = self
                .isolated
                .app_state(launched.pid)
                .unwrap_or(AppState::Running);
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
        self.isolated.launch(command, cwd, env)
    }

    /// Where the logs of the Shell, the buses and launched apps are.
    pub fn log_dir(&self) -> PathBuf {
        self.isolated.dirs().logs()
    }

    pub fn runtime_dir(&self) -> &Path {
        &self.isolated.dirs().runtime
    }

    pub fn base_dir(&self) -> &Path {
        &self.isolated.dirs().base
    }

    /// The address of the private session bus.
    pub fn bus_address(&self) -> String {
        self.isolated.dirs().bus_address()
    }

    pub fn shell_pid(&self) -> Option<u32> {
        self.isolated.shell_pid()
    }

    /// Finishes the recordings, releases input, ends the session and removes the desktop's
    /// processes and files. Tells which recordings were not collected.
    pub async fn close(self) -> CloseReport {
        let Desktop {
            capture,
            input,
            ui,
            conn,
            mut isolated,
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
        // Teardown waits for processes, so keep it off the async threads.
        let _ = tokio::task::spawn_blocking(move || isolated.teardown()).await;
        CloseReport { recordings }
    }
}

async fn connect(conn: &Connection) -> Result<(Input, Capture)> {
    let shell = ShellClient::new(conn).await?;
    let session = MutterSession::new(conn).await?;
    shell.hide_overview().await?;
    let input = Input::new(session, shell);
    input.warm_up().await?;
    let capture = Capture::start(conn, input.session()).await?;
    Ok((input, capture))
}
