//! A desktop the agent can drive. [`Desktop::open_isolated`] starts a private headless
//! GNOME Shell; everything after connecting works on any session bus.

mod config;
mod isolated;
mod watchdog;

use std::path::{Path, PathBuf};

use zbus::Connection;

pub use config::DesktopOptions;
use isolated::Isolated;

use crate::error::{CALL_TIMEOUT, Result, within};
use crate::input::Input;
use crate::mutter::{MonitorStream, MutterSession};
use crate::shell::{ShellClient, Window};

/// An application started on the desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launched {
    pub pid: u32,
    /// Everything the application printed.
    pub log: PathBuf,
}

pub struct Desktop {
    // Declared in the order they must go: the session first, the processes last.
    input: Input,
    conn: Connection,
    isolated: Isolated,
}

impl Desktop {
    /// Starts a private headless desktop. At most four can be open per process.
    /// If this fails, nothing is left behind.
    pub async fn open_isolated(options: DesktopOptions) -> Result<Self> {
        let (isolated, conn) = Isolated::start(&options).await?;
        match connect(&conn).await {
            Ok(input) => Ok(Self {
                input,
                conn,
                isolated,
            }),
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

    /// Releases input, ends the session and removes the desktop's processes and files.
    pub async fn close(self) {
        let Desktop {
            input,
            conn,
            mut isolated,
        } = self;
        input.close().await;
        let _ = within("close", CALL_TIMEOUT, async {
            conn.graceful_shutdown().await;
            Ok::<_, crate::error::Error>(())
        })
        .await;
        // Teardown waits for processes, so keep it off the async threads.
        let _ = tokio::task::spawn_blocking(move || isolated.teardown()).await;
    }
}

async fn connect(conn: &Connection) -> Result<Input> {
    let shell = ShellClient::new(conn).await?;
    let session = MutterSession::new(conn).await?;
    shell.hide_overview().await?;
    let input = Input::new(session, shell);
    input.warm_up().await?;
    Ok(input)
}
