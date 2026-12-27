//! The executor that plays steps on a real desktop. Each step calls the same library
//! function as the MCP tool of the same name; this file only turns a step into those calls
//! and writes the files a step makes into the folder of the run.
//!
//! The desktop is leased for one step at a time. If it was closed or died, the lease fails
//! and the step ends with `desktop_closed`.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};

use super::duration;
use super::runner::{Executor, StepContext, StepOutput};
use super::schema::{Action, Step, Wait, WaitWhat, WindowMatch};
use crate::capture::record::RecordOptions;
use crate::capture::screenshot::ScreenshotOptions;
use crate::desktop::{AppState, Condition, Desktop, Lease, Registry};
use crate::error::{Error, Result};

/// The file of the failure screenshot.
pub const FAILURE_SCREENSHOT: &str = "failure.png";
/// The file of the recording of the whole run.
pub const RUN_RECORDING: &str = "recording.webm";
/// How long the failure screenshot may take. A desktop that hangs has nothing to show.
const FAILURE_SCREENSHOT_LIMIT: Duration = Duration::from_secs(5);
/// How long it may take to let go of input, or to finish a recording.
const CLEANUP_LIMIT: Duration = Duration::from_secs(20);
/// The longest a recording of the whole run goes on.
pub const RUN_RECORDING_LIMIT: Duration = Duration::from_secs(3600);

/// A recording that a step or the run started and nobody has stopped yet.
struct Open {
    id: String,
    file: String,
}

pub struct DesktopSteps {
    registry: Arc<Registry>,
    desktop_id: String,
    dir: PathBuf,
    record_run: bool,
    run_recording: Option<Open>,
    step_recordings: Vec<Open>,
    /// Every file that a recording was started for, to report the ones that exist.
    recording_files: Vec<String>,
    /// Digits to pad the repeat and step numbers of file names to.
    widths: (usize, usize),
}

impl DesktopSteps {
    pub fn new(
        registry: Arc<Registry>,
        desktop_id: String,
        dir: PathBuf,
        record_run: bool,
        repeats: u32,
        steps: usize,
    ) -> Self {
        let digits = |n: usize| n.to_string().len();
        Self {
            registry,
            desktop_id,
            dir,
            record_run,
            run_recording: None,
            step_recordings: Vec::new(),
            recording_files: Vec::new(),
            widths: (digits(repeats as usize), digits(steps)),
        }
    }

    async fn lease(&self) -> Result<Lease<Desktop>> {
        self.registry
            .lease(&self.desktop_id)
            .await
            .map_err(|e| match e {
                Error::UnknownDesktop(_) => Error::DesktopClosed,
                other => other,
            })
    }

    /// `r1-s03-name.ext`: sorts in the order the steps ran.
    fn file_name(&self, context: StepContext, step: &Step, name: &str, extension: &str) -> String {
        let (rw, sw) = self.widths;
        format!(
            "r{:0rw$}-s{:0sw$}-{name}.{extension}",
            context.repeat, step.number
        )
    }

    /// Every arm runs boxed: in a debug build all temporaries of all arms share one stack
    /// frame, which overflowed the 2 MiB stack of a runtime thread.
    async fn step(&mut self, context: StepContext, step: &Step) -> Result<StepOutput> {
        let lease = self.lease().await?;
        let d = &*lease;
        let lease = &lease;
        match &step.action {
            Action::Launch { target, cwd, env } => {
                Box::pin(async {
                    let launched = lease.run(d.launch_app(target, cwd.as_deref(), env)).await?;
                    if let AppState::Exited { code } = launched.state
                        && code != Some(0)
                    {
                        return Err(Error::LaunchFailed(format!(
                            "the application ended right after it started ({})",
                            match code {
                                Some(code) => format!("exit code {code}"),
                                None => "a signal ended it".to_owned(),
                            }
                        )));
                    }
                    Ok(detail(json!({
                        "pid": launched.pid,
                        "window_id": launched.window.as_ref().map(|w| w.id),
                    })))
                })
                .await
            }
            Action::Activate(matcher) => {
                Box::pin(async {
                    let id = self.find_window(lease, matcher).await?;
                    let window = lease.run(d.activate_window(id)).await?;
                    Ok(detail(json!({ "window_id": window.id })))
                })
                .await
            }
            Action::Move { spot, duration } => {
                Box::pin(async {
                    let moved = lease.run(d.move_spot(spot, *duration)).await?;
                    Ok(detail(json!({ "at": [moved.at.0, moved.at.1] })))
                })
                .await
            }
            Action::Click {
                spot,
                button,
                count,
                modifiers,
            } => {
                Box::pin(async {
                    let clicked = lease
                        .run(d.click_spot(spot, *button, *count, modifiers))
                        .await?;
                    Ok(detail(json!({ "at": [clicked.at.0, clicked.at.1] })))
                })
                .await
            }
            Action::Drag {
                from,
                to,
                button,
                duration,
            } => {
                Box::pin(async {
                    let dragged = lease
                        .run(d.drag_spots(from, to, *button, *duration))
                        .await?;
                    Ok(detail(json!({ "at": [dragged.at.0, dragged.at.1] })))
                })
                .await
            }
            Action::Scroll { spot, amount } => {
                Box::pin(async {
                    let scrolled = lease.run(d.scroll_spot(spot.as_ref(), *amount)).await?;
                    Ok(detail(json!({ "at": [scrolled.at.0, scrolled.at.1] })))
                })
                .await
            }
            Action::Type { text, options } => {
                Box::pin(async {
                    // Never the text itself: it may be a password.
                    let chars = text.chars().count();
                    tracing::debug!(step = step.number, chars, "typing");
                    let method = lease.run(d.input().type_text(text, *options)).await?;
                    Ok(detail(json!({
                        "chars": chars,
                        "method": format!("{method:?}").to_lowercase(),
                    })))
                })
                .await
            }
            Action::Press(key) => {
                Box::pin(async {
                    lease.run(d.input().press_key(key)).await?;
                    Ok(StepOutput::default())
                })
                .await
            }
            Action::Screenshot {
                name,
                window,
                options,
            } => {
                Box::pin(async {
                    let mut options: ScreenshotOptions = *options;
                    if let Some(matcher) = window {
                        options.window = Some(self.find_window(lease, matcher).await?);
                    }
                    let shot = lease.run(d.screenshot(options)).await?;
                    let file = self.file_name(context, step, name, "png");
                    write_private(&self.dir, &file, &shot.png)?;
                    Ok(StepOutput {
                        files: vec![file],
                        detail: Some(json!({
                            "width": shot.width,
                            "height": shot.height,
                            "settled": shot.settled,
                        })),
                    })
                })
                .await
            }
            Action::RecordStart { fps, max_duration } => {
                Box::pin(async {
                    let file = self.file_name(context, step, "recording", "webm");
                    let started = lease
                        .run(d.record_start(RecordOptions {
                            monitor: None,
                            path: Some(self.dir.join(&file)),
                            fps: *fps,
                            max_duration: *max_duration,
                        }))
                        .await?;
                    self.recording_files.push(file.clone());
                    self.step_recordings.push(Open {
                        id: started.id,
                        file: file.clone(),
                    });
                    Ok(StepOutput {
                        files: vec![file],
                        detail: None,
                    })
                })
                .await
            }
            Action::RecordStop => {
                Box::pin(async {
                    let open = self.step_recordings.pop().ok_or_else(|| {
                        Error::InvalidArgument("no recording of this run is running".into())
                    })?;
                    let recording = lease.run(d.record_stop(&open.id, 0)).await?;
                    Ok(StepOutput {
                        files: vec![open.file],
                        detail: Some(json!({
                            "duration_ms": super::result::ms(recording.duration),
                            "frames": recording.frames,
                        })),
                    })
                })
                .await
            }
            // Boxed: a debug build gives every arm its own stack space in one frame.
            Action::WaitFor(wait) => Box::pin(self.wait(lease, wait, false)).await,
            Action::Assert(wait) => Box::pin(self.wait(lease, wait, true)).await,
            // The runner sleeps by itself, on its clock.
            Action::Sleep(_) => Ok(StepOutput::default()),
        }
    }

    /// The topmost window that matches.
    async fn find_window(&self, lease: &Lease, matcher: &WindowMatch) -> Result<u64> {
        let windows = lease.run(lease.windows()).await?;
        windows
            .iter()
            .rev()
            .find(|w| matcher.matches(w))
            .map(|w| w.id)
            .ok_or_else(|| Error::NoWindowMatches("the title or app id of this step".into()))
    }

    async fn wait(&mut self, lease: &Lease, wait: &Wait, assert: bool) -> Result<StepOutput> {
        let started = std::time::Instant::now();
        let (condition, what) = match &wait.what {
            WaitWhat::Window(m) => (
                Condition::Window {
                    title: m.title.clone(),
                    app_id: m.app_id.clone(),
                },
                "a window to appear",
            ),
            WaitWhat::WindowGone(m) => {
                // Every window that matches now must be gone. One that is gone already
                // counts at once.
                let windows = lease.run(lease.windows()).await?;
                let mut matched = true;
                for window in windows.iter().filter(|w| m.matches(w)) {
                    let left = wait.timeout.saturating_sub(started.elapsed());
                    let waited = lease
                        .run(lease.wait_for(
                            &Condition::WindowGone {
                                window_id: window.id,
                            },
                            left,
                        ))
                        .await?;
                    if !waited.matched {
                        matched = false;
                        break;
                    }
                }
                return self.waited(matched, "a window to go", started, wait.timeout, assert);
            }
            WaitWhat::Condition(c) => (
                c.clone(),
                match c {
                    Condition::Still { .. } => "the screen to be still",
                    Condition::ElementAppears(_) => "an element to appear",
                    Condition::ElementGone(_) => "an element to go",
                    Condition::ElementText { .. } => "the text of an element",
                    _ => "the condition",
                },
            ),
        };
        let waited = lease.run(lease.wait_for(&condition, wait.timeout)).await?;
        self.waited(waited.matched, what, started, wait.timeout, assert)
    }

    fn waited(
        &self,
        matched: bool,
        what: &str,
        started: std::time::Instant,
        timeout: Duration,
        assert: bool,
    ) -> Result<StepOutput> {
        if matched {
            return Ok(detail(json!({
                "elapsed_ms": super::result::ms(started.elapsed()),
            })));
        }
        // The messages say what was waited for, and quote nothing of the recipe.
        if assert {
            Err(Error::AssertionFailed(format!(
                "assert failed: {what} was not seen within {}",
                duration::format(timeout)
            )))
        } else {
            Err(Error::Timeout {
                what: format!("waiting for {what}"),
                seconds: timeout.as_secs_f64(),
            })
        }
    }
}

fn detail(value: Value) -> StepOutput {
    StepOutput {
        files: Vec::new(),
        detail: Some(value),
    }
}

/// Writes a new file with mode 0600. It never replaces a file.
pub fn write_private(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(name))?;
    file.write_all(bytes)?;
    Ok(())
}

impl Executor for DesktopSteps {
    async fn begin(&mut self) -> Result<Vec<String>> {
        if !self.record_run {
            return Ok(Vec::new());
        }
        let d = self.lease().await?;
        let started = d
            .run(d.record_start(RecordOptions {
                monitor: None,
                path: Some(self.dir.join(RUN_RECORDING)),
                fps: crate::capture::record::DEFAULT_FPS,
                max_duration: RUN_RECORDING_LIMIT,
            }))
            .await?;
        self.run_recording = Some(Open {
            id: started.id,
            file: RUN_RECORDING.to_owned(),
        });
        self.recording_files.push(RUN_RECORDING.to_owned());
        Ok(vec![RUN_RECORDING.to_owned()])
    }

    async fn run_step(&mut self, context: StepContext, step: &Step) -> Result<StepOutput> {
        self.step(context, step).await
    }

    async fn release_input(&mut self) {
        let release = async {
            if let Ok(d) = self.lease().await {
                d.input().release_all().await;
            }
        };
        let _ = tokio::time::timeout(CLEANUP_LIMIT, release).await;
    }

    async fn failure_screenshot(&mut self) -> Option<String> {
        let shot = async {
            let d = self.lease().await.ok()?;
            d.run(d.screenshot(ScreenshotOptions::default())).await.ok()
        };
        let shot = tokio::time::timeout(FAILURE_SCREENSHOT_LIMIT, shot)
            .await
            .ok()??;
        write_private(&self.dir, FAILURE_SCREENSHOT, &shot.png).ok()?;
        Some(FAILURE_SCREENSHOT.to_owned())
    }

    async fn finish(&mut self) -> Vec<String> {
        let open: Vec<Open> = self
            .step_recordings
            .drain(..)
            .chain(self.run_recording.take())
            .collect();
        if !open.is_empty() {
            let stop = async {
                if let Ok(d) = self.lease().await {
                    for recording in &open {
                        // A recording that ended by itself is collected the same way.
                        let _ = d.run(d.record_stop(&recording.id, 0)).await;
                    }
                }
            };
            let _ = tokio::time::timeout(CLEANUP_LIMIT, stop).await;
        }
        // What a recording left behind, also if it could not be stopped properly.
        self.recording_files
            .iter()
            .filter(|f| {
                std::fs::metadata(self.dir.join(f)).is_ok_and(|m| m.is_file() && m.len() > 0)
            })
            .cloned()
            .collect()
    }
}
