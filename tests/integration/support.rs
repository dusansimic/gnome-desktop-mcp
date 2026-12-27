//! Shared helpers: open desktops the way the tests need them, run the fixture app, read
//! its event log, and check that nothing is left behind.

use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use gnome_desktop_mcp::desktop::{Desktop, DesktopOptions};
use gnome_desktop_mcp::doctor::{self, SystemProbe};
use gnome_desktop_mcp::shell::Window;
use serde_json::Value;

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
        let report = doctor::run(&SystemProbe);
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

/// A desktop that copies its logs to `$GDM_TEST_ARTIFACTS/<test name>/` when the test fails.
pub struct TestDesktop {
    desktop: Option<Desktop>,
    name: String,
}

impl Deref for TestDesktop {
    type Target = Desktop;

    fn deref(&self) -> &Desktop {
        self.desktop.as_ref().expect("not closed")
    }
}

pub async fn open(options: DesktopOptions) -> TestDesktop {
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
        }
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

/// The GTK fixture app and its event log.
pub struct Fixture {
    log: PathBuf,
    /// Widget bounds, relative to the window: `[x, y, width, height]`.
    bounds: Value,
    pub window: Window,
}

impl Fixture {
    pub async fn launch(desktop: &Desktop) -> Self {
        let log = desktop.log_dir().join("fixture.jsonl");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/app.py");
        let command = vec![
            // Not `python3` from PATH: version managers put one there that has no GTK.
            "/usr/bin/python3".to_owned(),
            script.display().to_string(),
        ];
        let env = vec![("GDM_FIXTURE_LOG".to_owned(), log.display().to_string())];
        let launched = desktop
            .launch(&command, None, &env)
            .unwrap_or_else(|e| panic!("could not launch the fixture: {e}"));
        assert!(launched.pid > 0);

        let mut fixture = Fixture {
            log,
            bounds: Value::Null,
            window: placeholder_window(),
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
            if let (Some(layout), Some(window)) = (layout, window) {
                let state = (layout.clone(), window.frame);
                if last.as_ref() != Some(&state) {
                    last = Some(state);
                    stable_since = Instant::now();
                }
                if stable_since.elapsed() >= SETTLE {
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
        (
            f64::from(self.window.frame[0]) + v(0) + v(2) / 2.0,
            f64::from(self.window.frame[1]) + v(1) + v(3) / 2.0,
        )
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
