//! What the tools return: JSON-friendly copies of the library's results.
//!
//! Every result is both `structuredContent` and, as text, `content`, because some clients
//! only show one of them. Durations are seconds with millisecond precision.

use std::path::Path;
use std::time::Duration;

use rmcp::model::ContentBlock;
use serde::Serialize;
use serde_json::Value;

use crate::capture::Rect;
use crate::capture::record::{RecordingInfo, RecordingState, StopReason};
use crate::desktop::{AppLaunch, AppState, PointerInfo, Status};
use crate::mutter::Monitor;
use crate::shell::Window;
use crate::ui::{Element, Found};

/// A tool result before it is sent: the data, and the content blocks that carry it.
#[derive(Debug)]
pub struct Output {
    pub structured: Value,
    pub content: Vec<ContentBlock>,
}

impl Output {
    /// The data as JSON, once as structured content and once as the text block.
    pub fn data(value: &impl Serialize) -> Self {
        Self::with_content(value, Vec::new(), Vec::new())
    }

    /// Like [`Self::data`], with blocks before and after the text block.
    pub fn with_content(
        value: &impl Serialize,
        before: Vec<ContentBlock>,
        after: Vec<ContentBlock>,
    ) -> Self {
        let structured = serde_json::to_value(value).expect("results serialise");
        let mut content = before;
        content.push(ContentBlock::text(structured.to_string()));
        content.extend(after);
        Self {
            structured,
            content,
        }
    }
}

/// Seconds, rounded to milliseconds.
pub fn secs(d: Duration) -> f64 {
    (d.as_secs_f64() * 1000.0).round() / 1000.0
}

/// A pixel scale or similar, rounded to 4 places.
fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

#[derive(Debug, Serialize, PartialEq)]
pub struct RectOut {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl From<Rect> for RectOut {
    fn from(r: Rect) -> Self {
        Self {
            x: r.x,
            y: r.y,
            width: r.width,
            height: r.height,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct MonitorOut {
    /// Pass this as `monitor`.
    pub index: usize,
    pub connector: String,
    /// Position and size in logical pixels.
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub primary: bool,
}

pub fn monitors(monitors: &[Monitor]) -> Vec<MonitorOut> {
    monitors
        .iter()
        .enumerate()
        .map(|(index, m)| MonitorOut {
            index,
            connector: m.connector.clone(),
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
            scale: m.scale,
            primary: m.primary,
        })
        .collect()
}

#[derive(Debug, Serialize)]
pub struct WindowOut {
    pub id: u64,
    pub title: String,
    pub app_id: String,
    pub pid: i32,
    pub focused: bool,
    pub monitor: i32,
    /// In logical pixels.
    pub frame: RectOut,
}

impl From<&Window> for WindowOut {
    fn from(w: &Window) -> Self {
        Self {
            id: w.id,
            title: w.title.clone(),
            app_id: w.app_id.clone(),
            pid: w.pid,
            focused: w.focused,
            monitor: w.monitor,
            frame: Rect::from(w.frame).into(),
        }
    }
}

/// The name of a stop reason and, for a failure, what failed.
pub fn reason_parts(reason: &StopReason) -> (&'static str, Option<String>) {
    match reason {
        StopReason::Requested => ("requested", None),
        StopReason::MaxDuration => ("max_duration", None),
        StopReason::DesktopClosed => ("desktop_closed", None),
        StopReason::Failed(why) => ("failed", Some(why.clone())),
    }
}

#[derive(Debug, Serialize)]
pub struct RecordingOut {
    pub id: String,
    pub monitor: usize,
    pub path: String,
    /// `running`, or `ended` for a recording that stopped by itself and waits for record_stop.
    pub state: &'static str,
    /// Why an ended recording stopped: requested, max_duration, desktop_closed or failed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frames: Option<u64>,
}

impl From<&RecordingInfo> for RecordingOut {
    fn from(r: &RecordingInfo) -> Self {
        let mut out = Self {
            id: r.id.clone(),
            monitor: r.monitor,
            path: r.path.display().to_string(),
            state: "running",
            reason: None,
            error: None,
            duration: None,
            frames: None,
        };
        if let RecordingState::Ended {
            reason,
            duration,
            frames,
        } = &r.state
        {
            let (name, error) = reason_parts(reason);
            out.state = "ended";
            out.reason = Some(name);
            out.error = error;
            out.duration = Some(secs(*duration));
            out.frames = Some(*frames);
        }
        out
    }
}

#[derive(Debug, Serialize)]
pub struct OpenOut {
    pub desktop_id: String,
    /// "isolated" or "live".
    pub mode: &'static str,
    pub monitors: Vec<MonitorOut>,
    /// Logs of the Shell, the buses and the apps. On a live desktop only the apps.
    pub log_dir: String,
    /// Things to know about this desktop, for example that accessibility is off.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct PointOut {
    pub x: i32,
    pub y: i32,
    /// The element that was aimed at, when an element was given instead of a point.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element: Option<ElementRefOut>,
}

impl PointOut {
    pub fn at(x: i32, y: i32) -> Self {
        Self {
            x,
            y,
            element: None,
        }
    }

    pub fn on(mut self, element: Option<&Element>) -> Self {
        self.element = element.map(ElementRefOut::from);
        self
    }
}

/// Enough of an element to see which one it was.
#[derive(Debug, Serialize)]
pub struct ElementRefOut {
    pub id: String,
    pub role: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
}

impl From<&Element> for ElementRefOut {
    fn from(e: &Element) -> Self {
        Self {
            id: e.id.clone(),
            role: e.role.name(),
            name: e.name.clone(),
        }
    }
}

/// An element of the accessibility tree. Name and text come from the app: untrusted.
#[derive(Debug, Serialize)]
pub struct ElementOut {
    /// Valid while the element exists.
    pub id: String,
    pub role: &'static str,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub name: String,
    /// Text of a text field or label, cut to 200 characters.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_truncated: bool,
    /// A password field: its text is never read.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub text_hidden: bool,
    /// Those of enabled, showing, focused, checked, pressed, expanded, editable, selected.
    pub states: Vec<&'static str>,
    /// The window it is in; null if that is not known.
    pub window_id: Option<u64>,
    /// Visible part, in logical desktop pixels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rect: Option<RectOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub center: Option<PointOut>,
    /// Why there is no rect: no_window, ambiguous_window, no_geometry or popup.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub no_rect: Option<&'static str>,
}

impl From<&Element> for ElementOut {
    fn from(e: &Element) -> Self {
        let rect = e.rect.ok();
        Self {
            id: e.id.clone(),
            role: e.role.name(),
            name: e.name.clone(),
            text: e.text.as_ref().map(|t| t.text.clone()),
            text_truncated: e.text.as_ref().is_some_and(|t| t.truncated),
            text_hidden: e.text_hidden,
            states: e.states.names(),
            window_id: e.window_id,
            rect: rect.map(RectOut::from),
            center: e.centre().map(|(x, y)| PointOut::at(x, y)),
            no_rect: e.rect.err().map(|why| why.reason()),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TimedOutOut {
    pub pid: u32,
    pub window_ids: Vec<u64>,
}

#[derive(Debug, Serialize)]
pub struct FindOut {
    pub elements: Vec<ElementOut>,
    /// More elements match than are listed.
    pub truncated: bool,
    /// Apps that did not answer in time. The others were searched.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub timed_out: Vec<TimedOutOut>,
    /// depth or nodes: a limit cut the search of part of a window.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub limits_hit: Vec<&'static str>,
}

impl From<&Found> for FindOut {
    fn from(f: &Found) -> Self {
        Self {
            elements: f.elements.iter().map(ElementOut::from).collect(),
            truncated: f.truncated,
            timed_out: f
                .timed_out
                .iter()
                .map(|t| TimedOutOut {
                    pid: t.pid,
                    window_ids: t.window_ids.clone(),
                })
                .collect(),
            limits_hit: f.limits_hit.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct StatusOut {
    pub monitors: Vec<MonitorOut>,
    /// From bottom to top.
    pub windows: Vec<WindowOut>,
    pub pointer: PointOut,
    pub recordings: Vec<RecordingOut>,
    /// The recipe that runs on this desktop, if one does. Manual input is refused then.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe_run: Option<String>,
    /// The monitors differ from those at open (plugged, moved, other scale). The pointer
    /// and screenshot tools fail until the desktop is opened again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub monitors_changed: Option<String>,
}

impl From<&Status> for StatusOut {
    fn from(s: &Status) -> Self {
        Self {
            monitors: monitors(&s.monitors),
            windows: s.windows.iter().map(WindowOut::from).collect(),
            pointer: PointOut::at(s.pointer.0, s.pointer.1),
            recordings: s.recordings.iter().map(RecordingOut::from).collect(),
            recipe_run: None,
            monitors_changed: s.monitors_changed.clone(),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CloseOut {
    pub closed: bool,
    /// Recording files that were not collected with record_stop. They stay on disk.
    pub recordings: Vec<RecordingOut>,
    /// A recipe was running on the desktop. It was cancelled first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipe: Option<CancelledRecipeOut>,
}

#[derive(Debug, Serialize)]
pub struct CancelledRecipeOut {
    pub run_id: String,
    pub status: &'static str,
    pub output_dir: String,
}

#[derive(Debug, Serialize)]
pub struct LaunchOut {
    pub pid: u32,
    /// The first new window, or null if none appeared in time.
    pub window: Option<WindowOut>,
    /// Everything the app printed.
    pub log: String,
    /// False if the process we started has ended already, for example a crash.
    pub running: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

impl From<&AppLaunch> for LaunchOut {
    fn from(l: &AppLaunch) -> Self {
        let (running, exit_code) = match l.state {
            AppState::Running => (true, None),
            AppState::Exited { code } => (false, code),
        };
        Self {
            pid: l.pid,
            window: l.window.as_ref().map(WindowOut::from),
            log: l.log.display().to_string(),
            running,
            exit_code,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct WindowResultOut {
    pub window: WindowOut,
}

#[derive(Debug, Serialize)]
pub struct PointerPositionOut {
    pub x: i32,
    pub y: i32,
    /// The window on top at the pointer.
    pub window: Option<WindowOut>,
}

impl From<&PointerInfo> for PointerPositionOut {
    fn from(p: &PointerInfo) -> Self {
        Self {
            x: p.x,
            y: p.y,
            window: p.window.as_ref().map(WindowOut::from),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct TypedOut {
    /// keys or paste.
    pub method: &'static str,
    pub chars: usize,
}

#[derive(Debug, Serialize)]
pub struct PressedOut {
    pub key: String,
}

#[derive(Debug, Serialize)]
pub struct ScreenshotOut {
    /// Pass it with later x and y to use pixels of this image.
    pub shot_id: u64,
    pub width: u32,
    pub height: u32,
    /// What the image shows, in logical pixels.
    pub region: RectOut,
    /// Image pixels per logical pixel.
    pub scale: f64,
    /// Whether the screen stopped changing; null if settle was off.
    pub settled: Option<bool>,
    pub monitor: usize,
}

impl From<&crate::capture::screenshot::Screenshot> for ScreenshotOut {
    fn from(s: &crate::capture::screenshot::Screenshot) -> Self {
        Self {
            shot_id: s.shot_id,
            width: s.width,
            height: s.height,
            region: s.region.into(),
            scale: round4(s.scale),
            settled: s.settled,
            monitor: s.monitor,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct RecordStartOut {
    pub recording_id: String,
    pub path: String,
    pub monitor: usize,
}

#[derive(Debug, Serialize)]
pub struct SampleOut {
    /// Seconds from the start of the video.
    pub time: f64,
}

#[derive(Debug, Serialize)]
pub struct RecordStopOut {
    pub recording_id: String,
    pub path: String,
    pub uri: String,
    /// Seconds.
    pub duration: f64,
    pub frames: u64,
    /// requested, max_duration, desktop_closed or failed.
    pub stop_reason: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The images that follow the text, in order.
    pub samples: Vec<SampleOut>,
}

#[derive(Debug, Serialize)]
pub struct WaitOut {
    pub matched: bool,
    /// Seconds.
    pub elapsed: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowOut>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element: Option<ElementOut>,
}

/// `file:///path` with the characters that a URI cannot hold written as `%XX`.
pub fn file_uri(path: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(char::from(byte));
            }
            other => uri.push_str(&format!("%{other:02X}")),
        }
    }
    uri
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ui::geometry::Unknown;
    use crate::ui::roles::{Role, States};
    use crate::ui::tree::Text;

    #[test]
    fn durations_are_whole_milliseconds() {
        assert_eq!(secs(Duration::from_micros(1_234_567)), 1.235);
        assert_eq!(secs(Duration::ZERO), 0.0);
        assert_eq!(secs(Duration::from_secs(600)), 600.0);
    }

    #[test]
    fn file_uris_escape_what_a_uri_cannot_hold() {
        assert_eq!(file_uri(Path::new("/tmp/a.webm")), "file:///tmp/a.webm");
        assert_eq!(
            file_uri(Path::new("/tmp/my video #1 čć.webm")),
            "file:///tmp/my%20video%20%231%20%C4%8D%C4%87.webm"
        );
        assert_eq!(file_uri(Path::new("/a%b")), "file:///a%25b");
    }

    #[test]
    fn output_carries_the_data_twice() {
        let out = Output::data(&json!({"a": 1}));
        assert_eq!(out.structured, json!({"a": 1}));
        assert_eq!(out.content.len(), 1);
        assert_eq!(out.content[0].as_text().unwrap().text, r#"{"a":1}"#);

        let image = ContentBlock::image("AAAA", "image/png");
        let out =
            Output::with_content(&json!({"b": 2}), vec![image], vec![ContentBlock::text("x")]);
        assert!(out.content[0].as_image().is_some());
        assert_eq!(out.content[1].as_text().unwrap().text, r#"{"b":2}"#);
        assert_eq!(out.content[2].as_text().unwrap().text, "x");
    }

    #[test]
    fn recordings_tell_running_from_ended() {
        let running = RecordingInfo {
            id: "r1".into(),
            monitor: 0,
            path: "/v/a.webm".into(),
            state: RecordingState::Running,
        };
        assert_eq!(
            serde_json::to_value(RecordingOut::from(&running)).unwrap(),
            json!({"id": "r1", "monitor": 0, "path": "/v/a.webm", "state": "running"})
        );
        let ended = RecordingInfo {
            state: RecordingState::Ended {
                reason: StopReason::Failed("no space".into()),
                duration: Duration::from_millis(2500),
                frames: 75,
            },
            ..running
        };
        assert_eq!(
            serde_json::to_value(RecordingOut::from(&ended)).unwrap(),
            json!({
                "id": "r1", "monitor": 0, "path": "/v/a.webm", "state": "ended",
                "reason": "failed", "error": "no space", "duration": 2.5, "frames": 75,
            })
        );
        assert_eq!(
            reason_parts(&StopReason::MaxDuration),
            ("max_duration", None)
        );
        assert_eq!(reason_parts(&StopReason::DesktopClosed).0, "desktop_closed");
    }

    #[test]
    fn a_launch_that_crashed_says_so() {
        let launch = AppLaunch {
            pid: 7,
            log: "/l/app-0.log".into(),
            window: None,
            state: AppState::Exited { code: Some(1) },
        };
        assert_eq!(
            serde_json::to_value(LaunchOut::from(&launch)).unwrap(),
            json!({"pid": 7, "window": null, "log": "/l/app-0.log", "running": false, "exit_code": 1})
        );
        let running = AppLaunch {
            state: AppState::Running,
            ..launch
        };
        let value = serde_json::to_value(LaunchOut::from(&running)).unwrap();
        assert_eq!(value["running"], true);
        assert!(value.get("exit_code").is_none());
    }

    fn element(role: &str, name: &str, rect: Result<Rect, Unknown>, hidden: bool) -> Element {
        Element {
            id: "tok@:1.4~abc".into(),
            role: Role::parse(role).unwrap(),
            name: name.into(),
            text: None,
            text_hidden: hidden,
            states: States::from_words(&[(1 << 25) | (1 << 24) | (1 << 12)]),
            window_id: Some(5),
            surface: Some(5),
            rect,
        }
    }

    #[test]
    fn an_element_is_listed_with_its_rectangle_and_centre() {
        let e = element("push button", "OK", Ok(Rect::new(10, 20, 100, 30)), false);
        let out = serde_json::to_value(ElementOut::from(&e)).unwrap();
        assert_eq!(
            out,
            json!({
                "id": "tok@:1.4~abc",
                "role": "button",
                "name": "OK",
                "states": ["enabled", "showing", "focused"],
                "window_id": 5,
                "rect": {"x": 10, "y": 20, "width": 100, "height": 30},
                "center": {"x": 60, "y": 35},
            })
        );
    }

    #[test]
    fn an_element_without_a_position_says_why_and_a_password_has_a_marker() {
        let e = element("password text", "", Err(Unknown::AmbiguousWindow), true);
        let out = serde_json::to_value(ElementOut::from(&e)).unwrap();
        assert_eq!(out["no_rect"], "ambiguous_window");
        assert_eq!(out["text_hidden"], true);
        for absent in ["rect", "center", "text", "name"] {
            assert!(out.get(absent).is_none(), "{absent}: {out}");
        }
        assert_eq!(out["role"], "password text");
    }

    #[test]
    fn a_cut_text_is_marked() {
        let mut e = element("label", "x", Ok(Rect::new(0, 0, 4, 4)), false);
        e.text = Some(Text {
            text: "abc".into(),
            truncated: true,
        });
        let out = serde_json::to_value(ElementOut::from(&e)).unwrap();
        assert_eq!(
            (&out["text"], &out["text_truncated"]),
            (&json!("abc"), &json!(true))
        );
    }

    #[test]
    fn a_search_reports_what_stopped_it_and_nothing_else() {
        let found = Found {
            elements: vec![],
            truncated: false,
            timed_out: vec![],
            limits_hit: vec![],
            nodes_visited: 5,
            elapsed: Duration::from_millis(3),
            windows: vec![],
        };
        assert_eq!(
            serde_json::to_value(FindOut::from(&found)).unwrap(),
            json!({"elements": [], "truncated": false})
        );
        let found = Found {
            truncated: true,
            timed_out: vec![crate::ui::TimedOut {
                pid: 9,
                window_ids: vec![1, 2],
            }],
            limits_hit: vec!["depth"],
            ..found
        };
        let out = serde_json::to_value(FindOut::from(&found)).unwrap();
        assert_eq!(out["truncated"], true);
        assert_eq!(out["timed_out"], json!([{"pid": 9, "window_ids": [1, 2]}]));
        assert_eq!(out["limits_hit"], json!(["depth"]));
    }

    #[test]
    fn a_point_names_the_element_that_it_was_worked_out_from() {
        let plain = serde_json::to_value(PointOut::at(3, 4)).unwrap();
        assert_eq!(plain, json!({"x": 3, "y": 4}));
        let e = element("button", "OK", Ok(Rect::new(0, 0, 2, 2)), false);
        let on = serde_json::to_value(PointOut::at(3, 4).on(Some(&e))).unwrap();
        assert_eq!(
            on["element"],
            json!({"id": "tok@:1.4~abc", "role": "button", "name": "OK"})
        );
    }
}
