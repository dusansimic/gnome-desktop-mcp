//! Shared helpers: open desktops the way the tests need them, run the fixture app, read
//! its event log, and check that nothing is left behind.

use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use gnome_desktop_mcp::capture::Rect;
use gnome_desktop_mcp::capture::screenshot::{Screenshot, ScreenshotOptions};
use gnome_desktop_mcp::desktop::{Desktop, DesktopOptions};
use gnome_desktop_mcp::doctor::{self, SystemProbe};
use gnome_desktop_mcp::shell::Window;
use serde_json::Value;
use tokio::sync::{Semaphore, SemaphorePermit};

/// How long the fixture window must stay unchanged before a test uses its position.
const SETTLE: Duration = Duration::from_millis(500);
pub const WAIT: Duration = Duration::from_secs(20);
const FIXTURE_TITLE: &str = "GDM Fixture";

/// Options with the settings every test wants.
pub fn options() -> DesktopOptions {
    DesktopOptions {
        // The fixture and the checks assume UTF-8, whatever the machine is set to.
        env: vec![("LANG".into(), "C.UTF-8".into())],
        ..Default::default()
    }
}

pub fn options_with_layouts(layouts: &[&str]) -> DesktopOptions {
    DesktopOptions {
        keyboard_layouts: layouts.iter().map(|l| (*l).to_owned()).collect(),
        ..options()
    }
}

/// Fails with the doctor output if GNOME or its services are missing. Tests never skip.
fn check_machine() {
    static RESULT: OnceLock<Result<(), String>> = OnceLock::new();
    let result = RESULT.get_or_init(|| {
        let report = doctor::run(&SystemProbe::without_session());
        if report.ok() {
            Ok(())
        } else {
            Err(format!("doctor reports problems:\n{}", report.to_text()))
        }
    });
    if let Err(message) = result {
        panic!("{message}");
    }
}

/// A process may have four isolated desktops open, and tests run in parallel, so a test
/// that needs a desktop waits for a free slot.
static SLOTS: Semaphore = Semaphore::const_new(4);

/// A desktop that copies its logs to `$GDM_TEST_ARTIFACTS/<test name>/` when the test fails.
pub struct TestDesktop {
    desktop: Option<Desktop>,
    name: String,
    /// Given back when the desktop (and its partner, in a pair) is gone.
    _slots: Arc<SemaphorePermit<'static>>,
}

impl Deref for TestDesktop {
    type Target = Desktop;

    fn deref(&self) -> &Desktop {
        self.desktop.as_ref().expect("not closed")
    }
}

/// A slot of [`SLOTS`] that a detached desktop still uses.
pub struct Slot(#[allow(dead_code)] Arc<SemaphorePermit<'static>>);

pub async fn open(options: DesktopOptions) -> TestDesktop {
    let slots = SLOTS
        .acquire()
        .await
        .expect("the semaphore is never closed");
    open_with(options, Arc::new(slots)).await
}

/// Slots for desktops that the code under test opens itself (a recipe run, for example).
pub async fn reserve(count: u32) -> Slot {
    let slots = SLOTS
        .acquire_many(count)
        .await
        .expect("the semaphore is never closed");
    Slot(Arc::new(slots))
}

/// Two desktops for one test. They are taken together: two tests that each wait for a
/// second slot while holding the first could block each other forever.
pub async fn open_pair(options: DesktopOptions) -> (TestDesktop, TestDesktop) {
    let slots = SLOTS
        .acquire_many(2)
        .await
        .expect("the semaphore is never closed");
    let slots = Arc::new(slots);
    let first = open_with(options.clone(), slots.clone()).await;
    (first, open_with(options, slots).await)
}

async fn open_with(options: DesktopOptions, slots: Arc<SemaphorePermit<'static>>) -> TestDesktop {
    check_machine();
    let desktop = Desktop::open_isolated(options)
        .await
        .unwrap_or_else(|e| panic!("could not open the desktop: {e}"));
    if let Ok(own) = std::env::var("DBUS_SESSION_BUS_ADDRESS") {
        assert_ne!(
            desktop.bus_address(),
            own,
            "refusing to use the developer's session bus"
        );
    }
    let name = std::thread::current()
        .name()
        .unwrap_or("unnamed")
        .replace("::", "_");
    TestDesktop {
        desktop: Some(desktop),
        name,
        _slots: slots,
    }
}

impl TestDesktop {
    /// Closes normally and returns where the desktop was, to check it left nothing.
    pub async fn close(mut self) -> Footprint {
        let desktop = self.desktop.take().expect("not closed");
        let footprint = Footprint::of(&desktop);
        desktop.close().await;
        footprint
    }

    /// Hands the desktop over, for a test that closes it some other way (a registry, for
    /// example). The returned guard keeps the slot until it is dropped.
    pub fn detach(mut self) -> (Desktop, Slot) {
        let desktop = self.desktop.take().expect("not closed");
        (desktop, Slot(self._slots.clone()))
    }

    /// Closes normally and returns what the desktop reports about its recordings.
    pub async fn detach_close(mut self) -> gnome_desktop_mcp::desktop::CloseReport {
        self.desktop.take().expect("not closed").close().await
    }

    /// Drops without `close`, which must clean up as well.
    pub fn drop_now(mut self) -> Footprint {
        let desktop = self.desktop.take().expect("not closed");
        let footprint = Footprint::of(&desktop);
        drop(desktop);
        footprint
    }
}

impl Drop for TestDesktop {
    fn drop(&mut self) {
        let (Some(desktop), Some(root)) = (&self.desktop, std::env::var_os("GDM_TEST_ARTIFACTS"))
        else {
            return;
        };
        if std::thread::panicking() {
            let target = PathBuf::from(root).join(&self.name);
            if let Err(e) = copy_dir(&desktop.log_dir(), &target) {
                eprintln!("could not save logs to {}: {e}", target.display());
            }
            save_last_screenshot(desktop, &target.join("last-screenshot.png"));
        }
    }
}

/// Saves what the desktop shows now, if it can still tell. A desktop that has died or hangs
/// has nothing to show, and that must not hide the failure of the test.
fn save_last_screenshot(desktop: &Desktop, file: &Path) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    // The test thread is inside the runtime and cannot block on it, so ask from another.
    let shot = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let options = ScreenshotOptions {
                    settle: false,
                    ..Default::default()
                };
                runtime.block_on(async {
                    tokio::time::timeout(Duration::from_secs(5), desktop.screenshot(options)).await
                })
            })
            .join()
    });
    match shot {
        Ok(Ok(Ok(shot))) => {
            if let Err(e) = fs::write(file, shot.png) {
                eprintln!("could not save {}: {e}", file.display());
            }
        }
        _ => eprintln!("no last screenshot to save"),
    }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            fs::copy(entry.path(), to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

/// Where a desktop lived, so tests can check that nothing of it remains.
#[derive(Debug, Clone)]
pub struct Footprint {
    pub runtime: PathBuf,
    pub base: PathBuf,
}

impl Footprint {
    pub fn of(desktop: &Desktop) -> Self {
        Self {
            runtime: desktop.runtime_dir().to_owned(),
            base: desktop.base_dir().to_owned(),
        }
    }

    /// What is still there: directories, mounts, and processes that were started on the
    /// desktop (they carry its private runtime dir in their environment).
    pub fn leftovers(&self) -> Vec<String> {
        let mut found = Vec::new();
        for dir in [&self.runtime, &self.base] {
            if dir.exists() {
                found.push(format!("directory {}", dir.display()));
            }
        }
        if let Ok(mounts) = fs::read_to_string("/proc/self/mounts") {
            for line in mounts.lines() {
                let point = line.split_whitespace().nth(1).unwrap_or_default();
                if Path::new(point).starts_with(&self.runtime)
                    || Path::new(point).starts_with(&self.base)
                {
                    found.push(format!("mount {point}"));
                }
            }
        }
        let wanted = format!("XDG_RUNTIME_DIR={}", self.runtime.display());
        for (pid, name) in live_processes() {
            let Ok(environ) = fs::read(format!("/proc/{pid}/environ")) else {
                continue;
            };
            if environ
                .split(|b| *b == 0)
                .any(|var| var == wanted.as_bytes())
            {
                found.push(format!("process {pid} ({name})"));
            }
        }
        found
    }

    pub fn assert_clean(&self) {
        let left = self.leftovers();
        assert!(left.is_empty(), "left behind: {left:#?}");
    }

    /// Polls until nothing is left; for cleanup done by a helper after the owner died.
    pub fn wait_clean(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let left = self.leftovers();
            if left.is_empty() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "still left after {timeout:?}: {left:#?}"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Pid and command name of every process that is not a zombie.
fn live_processes() -> Vec<(i32, String)> {
    let Ok(entries) = fs::read_dir("/proc") else {
        return Vec::new();
    };
    entries
        .filter_map(|e| {
            let pid: i32 = e.ok()?.file_name().to_str()?.parse().ok()?;
            let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
            let (before, after) = stat.rsplit_once(')')?;
            let name = before.split_once('(')?.1.to_owned();
            let state = after.split_whitespace().next()?;
            (state != "Z").then_some((pid, name))
        })
        .collect()
}

/// Polls until `check` returns something. Panics with `what` after `timeout`.
pub async fn eventually<T>(
    what: &str,
    timeout: Duration,
    mut check: impl FnMut() -> Option<T>,
) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?}: {what}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub fn pid_of(pid: u32) -> rustix::process::Pid {
    rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap()
}

/// Continues a stopped process, also when the test fails. Only for a pid that the test
/// started.
pub struct Stopped(u32);

impl Stopped {
    pub fn new(pid: u32) -> Self {
        rustix::process::kill_process(pid_of(pid), rustix::process::Signal::STOP).unwrap();
        Self(pid)
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        let _ = rustix::process::kill_process(pid_of(self.0), rustix::process::Signal::CONT);
    }
}

/// The GTK fixture app and its event log.
pub struct Fixture {
    log: PathBuf,
    /// Widget bounds, relative to the window: `[x, y, width, height]`.
    bounds: Value,
    pub window: Window,
    /// How many desktop units one unit of the app is. 1 everywhere, except in the physical
    /// layout mode on a scaled monitor, where the window frame is that many times bigger.
    stage_factor: f64,
    /// The process of the app, which the test started.
    pub pid: u32,
}

impl Fixture {
    pub async fn launch(desktop: &Desktop) -> Self {
        Self::launch_with(desktop, &[]).await
    }

    /// Like [`Self::launch`], with more environment for the fixture (see its docstring).
    pub async fn launch_with(desktop: &Desktop, extra_env: &[(&str, &str)]) -> Self {
        let log = desktop.log_dir().join("fixture.jsonl");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/app.py");
        let command = vec![
            // Not `python3` from PATH: version managers put one there that has no GTK.
            "/usr/bin/python3".to_owned(),
            script.display().to_string(),
        ];
        let mut env = vec![("GDM_FIXTURE_LOG".to_owned(), log.display().to_string())];
        env.extend(
            extra_env
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
        );
        let launched = desktop
            .launch(&command, None, &env)
            .unwrap_or_else(|e| panic!("could not launch the fixture: {e}"));
        assert!(launched.pid > 0);

        let mut fixture = Fixture {
            log,
            bounds: Value::Null,
            window: placeholder_window(),
            stage_factor: 1.0,
            pid: launched.pid,
        };
        // The window is placed and resized after it appears, so wait until neither the
        // layout it reports nor its frame has changed for a while.
        let deadline = Instant::now() + WAIT;
        let mut last = None;
        let mut stable_since = Instant::now();
        loop {
            let layout = fixture
                .events_of("layout")
                .pop()
                .map(|e| e["bounds"].clone());
            let window = desktop
                .windows()
                .await
                .expect("list windows")
                .into_iter()
                .find(|w| w.title == FIXTURE_TITLE);
            // A window that is not shown yet has an empty frame; do not settle on that.
            let window = window.filter(|w| w.frame[2] > 0 && w.frame[3] > 0);
            if let (Some(layout), Some(window)) = (layout, window) {
                let state = (layout.clone(), window.frame);
                if last.as_ref() != Some(&state) {
                    last = Some(state);
                    stable_since = Instant::now();
                }
                if stable_since.elapsed() >= SETTLE {
                    let app_width = fixture
                        .events_of("layout")
                        .pop()
                        .and_then(|e| e["size"][0].as_f64())
                        .filter(|w| *w > 0.0);
                    if let Some(app_width) = app_width {
                        let ratio = f64::from(window.frame[2]) / app_width;
                        if ratio > 1.5 {
                            fixture.stage_factor = ratio.round();
                        }
                    }
                    fixture.bounds = layout;
                    fixture.window = window;
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "the fixture window never settled; app log: {}",
                fs::read_to_string(&launched.log).unwrap_or_default()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        fixture
    }

    /// Every event logged so far.
    pub fn events(&self) -> Vec<Value> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    pub fn events_of(&self, kind: &str) -> Vec<Value> {
        self.events()
            .into_iter()
            .filter(|e| e["event"] == kind)
            .collect()
    }

    /// Waits for an event of `kind` that matches, after the first `skip` events of that kind.
    pub async fn wait_event(
        &self,
        what: &str,
        kind: &str,
        skip: usize,
        matches: impl Fn(&Value) -> bool,
    ) -> Value {
        eventually(what, WAIT, || {
            self.events_of(kind)
                .into_iter()
                .skip(skip)
                .find(|e| matches(e))
        })
        .await
    }

    /// Waits until the text of `widget` is `expected`, or fails showing the last text.
    pub async fn wait_text(&self, widget: &str, expected: &str) {
        let deadline = Instant::now() + WAIT;
        loop {
            let last = self.text(widget);
            if last == expected {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{widget} holds {last:?} instead of {expected:?}"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    pub fn text(&self, widget: &str) -> String {
        self.events_of("text")
            .into_iter()
            .rfind(|e| e["widget"] == widget)
            .and_then(|e| e["text"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    /// The centre of a widget in logical desktop pixels. GTK reports positions relative
    /// to the window without its client-side shadow, which is the frame rectangle.
    pub fn center(&self, widget: &str) -> (f64, f64) {
        let b = &self.bounds[widget];
        let v = |i: usize| {
            b[i].as_f64()
                .unwrap_or_else(|| panic!("no bounds for {widget}"))
        };
        let f = self.stage_factor;
        (
            f64::from(self.window.frame[0]) + (v(0) + v(2) / 2.0) * f,
            f64::from(self.window.frame[1]) + (v(1) + v(3) / 2.0) * f,
        )
    }

    /// A widget's rectangle in logical desktop pixels, shrunk inwards to whole pixels.
    pub fn rect(&self, widget: &str) -> Rect {
        let b = &self.bounds[widget];
        let v = |i: usize| {
            b[i].as_f64()
                .unwrap_or_else(|| panic!("no bounds for {widget}"))
        };
        let f = self.stage_factor;
        let x = f64::from(self.window.frame[0]) + v(0) * f;
        let y = f64::from(self.window.frame[1]) + v(1) * f;
        let (right, bottom) = (x + v(2) * f, y + v(3) * f);
        let (x, y) = (x.ceil() as i32, y.ceil() as i32);
        Rect::new(x, y, right.floor() as i32 - x, bottom.floor() as i32 - y)
    }

    pub fn size(&self, widget: &str) -> (f64, f64) {
        let b = &self.bounds[widget];
        (b[2].as_f64().unwrap(), b[3].as_f64().unwrap())
    }
}

fn placeholder_window() -> Window {
    Window {
        id: 0,
        title: String::new(),
        app_id: String::new(),
        pid: 0,
        focused: false,
        monitor: 0,
        frame: [0; 4],
        buffer: [0; 4],
    }
}

/// The colours of the fixture's indicator, which a click flips (see `tests/fixture/app.py`).
pub const RED: [u8; 3] = [220, 30, 30];
pub const GREEN: [u8; 3] = [30, 200, 30];

pub fn decode(png: &[u8]) -> image::RgbImage {
    image::load_from_memory(png)
        .expect("the screenshot is a PNG")
        .to_rgb8()
}

/// The colour of a widget in an image, or `None` if its area has more than one colour.
/// `origin` is the logical position of the image's top left corner and `scale` its pixels
/// per logical pixel. The pixels are the subject of the capture tests; every other test
/// asserts on events and text instead.
pub fn uniform_colour(
    image: &image::RgbImage,
    origin: (i32, i32),
    scale: f64,
    widget: Rect,
) -> Option<[u8; 3]> {
    const MARGIN: i32 = 3;
    let to_px = |logical: i32, origin: i32| (f64::from(logical - origin) * scale) as u32;
    let (x0, y0) = (
        to_px(widget.x + MARGIN, origin.0),
        to_px(widget.y + MARGIN, origin.1),
    );
    let (x1, y1) = (
        to_px(widget.x + widget.width - MARGIN, origin.0),
        to_px(widget.y + widget.height - MARGIN, origin.1),
    );
    assert!(
        x1 <= image.width() && y1 <= image.height() && x0 < x1 && y0 < y1,
        "{widget:?} is not inside the image"
    );
    let first = image.get_pixel(x0, y0).0;
    (y0..y1)
        .all(|y| (x0..x1).all(|x| image.get_pixel(x, y).0 == first))
        .then_some(first)
}

/// [`uniform_colour`] for a screenshot.
pub fn shot_colour(shot: &Screenshot, widget: Rect) -> Option<[u8; 3]> {
    uniform_colour(
        &decode(&shot.png),
        (shot.region.x, shot.region.y),
        shot.scale,
        widget,
    )
}

/// The mean colour of a widget in a (lossy) video frame, within `tolerance` of `expected`
/// on every channel. Compression changes colours slightly, so a video is never compared
/// pixel by pixel.
pub fn is_roughly(
    image: &image::RgbImage,
    origin: (i32, i32),
    scale: f64,
    widget: Rect,
    expected: [u8; 3],
) -> bool {
    let to_px = |logical: i32, origin: i32| (f64::from(logical - origin) * scale) as u32;
    let (x0, y0) = (to_px(widget.x + 3, origin.0), to_px(widget.y + 3, origin.1));
    let (x1, y1) = (
        to_px(widget.x + widget.width - 3, origin.0),
        to_px(widget.y + widget.height - 3, origin.1),
    );
    let count = f64::from((x1 - x0) * (y1 - y0));
    let mut sum = [0.0; 3];
    for y in y0..y1 {
        for x in x0..x1 {
            for (total, v) in sum.iter_mut().zip(image.get_pixel(x, y).0) {
                *total += f64::from(v);
            }
        }
    }
    sum.iter()
        .zip(expected)
        .all(|(total, want)| (total / count - f64::from(want)).abs() <= 25.0)
}
