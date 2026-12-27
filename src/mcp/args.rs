//! Arguments of the tools. Each type is both the JSON Schema the agent sees and the
//! parser of what it sent: unknown fields are refused, ranges are in the schema and checked
//! again here, because a client may not validate.
//!
//! Conversion into library types is a pure function of the arguments, so it is unit tested.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Deserialize;

use crate::capture::Rect;
use crate::capture::record::RecordOptions;
use crate::capture::screenshot::ScreenshotOptions;
use crate::desktop::wait::{self, Condition};
use crate::desktop::{AppTarget, DesktopOptions, Spot};
use crate::error::{Error, Result};
use crate::input::{Button, Modifier, Scroll, TypeMethod, TypeOptions};
use crate::ui::query::DEFAULT_RESULTS;
use crate::ui::{FindOptions, Query, Target};

fn bad<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::InvalidArgument(message.into()))
}

/// Seconds from 0 to `max` as a duration.
fn seconds(name: &str, value: f64, max: f64) -> Result<Duration> {
    if value.is_finite() && (0.0..=max).contains(&value) {
        Ok(Duration::from_secs_f64(value))
    } else {
        bad(format!("{name} must be between 0 and {max} seconds"))
    }
}

fn pairs(map: &BTreeMap<String, String>) -> Vec<(String, String)> {
    map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// `1280x800` as width and height.
pub fn parse_size(size: &str) -> Result<(u32, u32)> {
    let parsed = size.split_once(['x', 'X']).and_then(|(w, h)| {
        let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        (digits(w) && digits(h)).then(|| Some((w.parse().ok()?, h.parse().ok()?)))
    });
    match parsed.flatten() {
        Some(size) => Ok(size),
        None => bad(format!(
            "size {size:?} is not WIDTHxHEIGHT, for example 1280x800"
        )),
    }
}

fn default_size() -> String {
    "1280x800".to_owned()
}

fn one() -> f64 {
    1.0
}

fn yes() -> bool {
    true
}

fn one_count() -> u32 {
    1
}

fn default_timeout() -> f64 {
    wait::DEFAULT_TIMEOUT.as_secs_f64()
}

fn default_fps() -> u32 {
    crate::capture::record::DEFAULT_FPS
}

fn default_max_duration() -> f64 {
    crate::capture::record::DEFAULT_MAX_DURATION.as_secs_f64()
}

fn default_frames() -> usize {
    crate::capture::record::DEFAULT_SAMPLES
}

fn default_drag() -> f64 {
    0.5
}

fn default_results() -> usize {
    DEFAULT_RESULTS
}

/// An element: by the id that ui_find gave, or by filters that are evaluated when it is used.
/// Each use describes it, so that the schema does not repeat the same words.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ElementArg {
    pub id: Option<String>,
    pub window_id: Option<u64>,
    pub role: Option<String>,
    pub name: Option<String>,
    pub text: Option<String>,
}

impl ElementArg {
    pub fn target(&self) -> Result<Target> {
        let query = Query {
            window_id: self.window_id,
            role: self.role.clone(),
            name: self.name.clone(),
            text: self.text.clone(),
        };
        let target = match &self.id {
            Some(_) if query != Query::default() => {
                return bad("give the element as an id, or as filters, not both");
            }
            Some(id) => Target::Id(id.clone()),
            None => Target::Query(query),
        };
        target.validate()?;
        Ok(target)
    }
}

/// A point, or an element, from the arguments of a tool that aims the pointer.
fn spot(
    x: Option<f64>,
    y: Option<f64>,
    shot_id: Option<u64>,
    element: Option<&ElementArg>,
) -> Result<Spot> {
    match (x, y, element) {
        (Some(x), Some(y), None) => Ok(Spot::Point { x, y, shot_id }),
        (None, None, Some(element)) if shot_id.is_none() => Ok(Spot::Element(element.target()?)),
        (None, None, Some(_)) => bad("shot_id goes with x and y, not with an element"),
        (_, _, Some(_)) => bad("give x and y, or an element, not both"),
        (Some(_), None, None) | (None, Some(_), None) => bad("give both x and y"),
        (None, None, None) => bad("give x and y, or an element"),
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct UiFindArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Only this window (and its popups), from desktop_status.
    pub window_id: Option<u64>,
    /// Role: button, toggle button, text, label, check box, menu item, list item... Give at least one filter.
    pub role: Option<String>,
    /// Part of the accessible name, ignoring case.
    pub name: Option<String>,
    /// Part of the text of a text field or label, ignoring case.
    pub text: Option<String>,
    /// Also elements that are not showing.
    #[serde(default)]
    pub include_hidden: bool,
    /// Most results to return.
    #[serde(default = "default_results")]
    #[schemars(range(min = 1, max = 100))]
    pub limit: usize,
}

impl UiFindArgs {
    pub fn query(&self) -> Query {
        Query {
            window_id: self.window_id,
            role: self.role.clone(),
            name: self.name.clone(),
            text: self.text.clone(),
        }
    }

    pub fn options(&self) -> FindOptions {
        FindOptions {
            include_hidden: self.include_hidden,
            limit: self.limit,
        }
    }

    /// Checked before the desktop is looked up, like the other arguments.
    pub fn check(&self) -> Result<()> {
        self.query().validate_for_search()?;
        self.query().compile(self.include_hidden)?;
        self.options().validate()
    }
}

// Which desktop to open. No doc comments here: they would turn the schema into `oneOf`.
// Isolated is a private headless desktop; live is the real desktop of the user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum OpenMode {
    #[default]
    Isolated,
    Live,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DesktopOpenArgs {
    /// "isolated" (default) starts a private desktop. "live" acts on the REAL desktop of the
    /// user, with all that is on it: open windows, documents, sessions and the clipboard. The
    /// user must allow it (server flag --allow-live), and the other arguments must not be
    /// given. Closing a live desktop closes nothing of the user.
    #[serde(default)]
    pub mode: OpenMode,
    /// Monitor size in pixels, WIDTHxHEIGHT. Default 1280x800. Isolated only.
    #[schemars(regex(pattern = r"^[0-9]+x[0-9]+$"))]
    pub size: Option<String>,
    /// Display scale, 1 to 4. Default 1. Coordinates stay logical pixels. Isolated only.
    #[schemars(range(min = 1.0, max = 4.0))]
    pub scale: Option<f64>,
    /// Extra environment variables for every process, name to value. Isolated only.
    pub env: Option<BTreeMap<String, String>>,
    /// Keyboard layouts such as ["us", "rs+latin"]; the first is active. Default ["us"].
    /// Isolated only.
    #[schemars(length(min = 1))]
    pub layouts: Option<Vec<String>>,
    /// Show notification banners. They cover part of the screen. Isolated only.
    pub notifications: Option<bool>,
}

/// What `desktop_open` asks for, after checking the arguments against the mode.
#[derive(Debug, PartialEq)]
pub enum OpenPlan {
    Isolated(DesktopOptions),
    Live,
}

impl DesktopOpenArgs {
    pub fn mode(&self) -> OpenMode {
        self.mode
    }

    pub fn plan(&self) -> Result<OpenPlan> {
        match self.mode() {
            OpenMode::Isolated => self.options().map(OpenPlan::Isolated),
            OpenMode::Live => {
                let given = [
                    ("size", self.size.is_some()),
                    ("scale", self.scale.is_some()),
                    ("env", self.env.is_some()),
                    ("layouts", self.layouts.is_some()),
                    ("notifications", self.notifications.is_some()),
                ];
                match given.iter().find(|(_, given)| *given) {
                    Some((name, _)) => bad(format!(
                        "{name} cannot be set in live mode: the live desktop is the session of the user, and it is not changed"
                    )),
                    None => Ok(OpenPlan::Live),
                }
            }
        }
    }

    /// The options of an isolated desktop.
    pub fn options(&self) -> Result<DesktopOptions> {
        let size = self.size.clone().unwrap_or_else(default_size);
        let mut options = DesktopOptions {
            monitors: vec![parse_size(&size)?],
            scale: self.scale.unwrap_or_else(one),
            env: self.env.as_ref().map(pairs).unwrap_or_default(),
            notifications: self.notifications.unwrap_or_default(),
            ..Default::default()
        };
        if let Some(layouts) = &self.layouts {
            options.keyboard_layouts.clone_from(layouts);
        }
        options.validate()?;
        Ok(options)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DesktopArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct AppLaunchArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Desktop file id, such as org.gnome.TextEditor.
    pub app_id: Option<String>,
    /// Program and arguments, such as ["gnome-calculator"].
    #[schemars(length(min = 1))]
    pub command: Option<Vec<String>>,
    /// Working directory, an absolute path.
    pub cwd: Option<String>,
    /// Extra environment variables for the app, name to value.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

impl AppLaunchArgs {
    pub fn target(&self) -> Result<AppTarget> {
        match (&self.app_id, &self.command) {
            (Some(id), None) => Ok(AppTarget::Id(id.clone())),
            (None, Some(command)) if command.first().is_some_and(|p| !p.is_empty()) => {
                Ok(AppTarget::Command(command.clone()))
            }
            (None, Some(_)) => bad("command needs a program as its first item"),
            (Some(_), Some(_)) => bad("give app_id or command, not both"),
            (None, None) => bad("give app_id or command"),
        }
    }

    pub fn cwd(&self) -> Result<Option<PathBuf>> {
        match &self.cwd {
            Some(cwd) if !cwd.starts_with('/') => bad("cwd must be an absolute path"),
            other => Ok(other.as_ref().map(PathBuf::from)),
        }
    }

    pub fn env(&self) -> Vec<(String, String)> {
        pairs(&self.env)
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WindowActivateArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Window id from desktop_status.
    pub window_id: u64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PointerMoveArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Logical pixels from the left, or image pixels if shot_id is given.
    #[schemars(range(min = 0.0))]
    pub x: Option<f64>,
    /// Logical pixels from the top, or image pixels if shot_id is given.
    #[schemars(range(min = 0.0))]
    pub y: Option<f64>,
    /// Screenshot that x and y refer to.
    pub shot_id: Option<u64>,
    /// Instead of x, y: an element, by id from ui_find or by filters window_id, role, name, text.
    pub element: Option<ElementArg>,
    /// Seconds to take for the move, 0 to 30. Default: jump.
    #[schemars(range(min = 0.0, max = 30.0))]
    pub duration: Option<f64>,
}

impl PointerMoveArgs {
    pub fn spot(&self) -> Result<Spot> {
        spot(self.x, self.y, self.shot_id, self.element.as_ref())
    }

    pub fn duration(&self) -> Result<Option<Duration>> {
        self.duration
            .map(|d| seconds("duration", d, 30.0))
            .transpose()
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ButtonArg {
    #[default]
    Left,
    Right,
    Middle,
}

impl From<ButtonArg> for Button {
    fn from(b: ButtonArg) -> Self {
        match b {
            ButtonArg::Left => Self::Left,
            ButtonArg::Right => Self::Right,
            ButtonArg::Middle => Self::Middle,
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ModifierArg {
    Ctrl,
    Shift,
    Alt,
    Super,
    Altgr,
}

impl From<ModifierArg> for Modifier {
    fn from(m: ModifierArg) -> Self {
        match m {
            ModifierArg::Ctrl => Self::Ctrl,
            ModifierArg::Shift => Self::Shift,
            ModifierArg::Alt => Self::Alt,
            ModifierArg::Super => Self::Super,
            ModifierArg::Altgr => Self::AltGr,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PointerClickArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Logical pixels from the left, or image pixels if shot_id is given.
    #[schemars(range(min = 0.0))]
    pub x: Option<f64>,
    /// Logical pixels from the top, or image pixels if shot_id is given.
    #[schemars(range(min = 0.0))]
    pub y: Option<f64>,
    /// Screenshot that x and y refer to.
    pub shot_id: Option<u64>,
    /// Instead of x, y: an element, by id from ui_find or by filters window_id, role, name, text.
    pub element: Option<ElementArg>,
    #[serde(default)]
    pub button: ButtonArg,
    /// 2 is a double click.
    #[serde(default = "one_count")]
    #[schemars(range(min = 1, max = 3))]
    pub count: u32,
    /// Keys held during the click.
    #[serde(default)]
    pub modifiers: Vec<ModifierArg>,
}

impl PointerClickArgs {
    pub fn spot(&self) -> Result<Spot> {
        spot(self.x, self.y, self.shot_id, self.element.as_ref())
    }

    pub fn modifiers(&self) -> Vec<Modifier> {
        self.modifiers.iter().map(|&m| m.into()).collect()
    }

    pub fn count(&self) -> Result<u32> {
        if (1..=3).contains(&self.count) {
            Ok(self.count)
        } else {
            bad("count must be 1, 2 or 3")
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PointArg {
    /// Logical pixels from the left, or image pixels if shot_id is given.
    #[schemars(range(min = 0.0))]
    pub x: Option<f64>,
    /// Logical pixels from the top, or image pixels if shot_id is given.
    #[schemars(range(min = 0.0))]
    pub y: Option<f64>,
    /// Instead of x, y: an element, as in pointer_click.
    pub element: Option<ElementArg>,
}

impl PointArg {
    fn spot(&self, shot_id: Option<u64>) -> Result<Spot> {
        // The screenshot belongs to the ends that are points.
        let shot_id = self.element.is_none().then_some(shot_id).flatten();
        spot(self.x, self.y, shot_id, self.element.as_ref())
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PointerDragArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Where to press the button.
    pub from: PointArg,
    /// Where to release it.
    pub to: PointArg,
    /// Screenshot that both points refer to.
    pub shot_id: Option<u64>,
    #[serde(default)]
    pub button: ButtonArg,
    /// Seconds the move takes, 0 to 30.
    #[serde(default = "default_drag")]
    #[schemars(range(min = 0.0, max = 30.0))]
    pub duration: f64,
}

impl PointerDragArgs {
    pub fn spots(&self) -> Result<(Spot, Spot)> {
        Ok((self.from.spot(self.shot_id)?, self.to.spot(self.shot_id)?))
    }

    pub fn duration(&self) -> Result<Duration> {
        seconds("duration", self.duration, 30.0)
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ScrollUnit {
    #[default]
    Steps,
    Pixels,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PointerScrollArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Move the pointer here first (with y). Default: scroll where the pointer is.
    #[schemars(range(min = 0.0))]
    pub x: Option<f64>,
    #[schemars(range(min = 0.0))]
    pub y: Option<f64>,
    /// Screenshot that x and y refer to.
    pub shot_id: Option<u64>,
    /// Instead of x, y: an element, as in pointer_click.
    pub element: Option<ElementArg>,
    /// Horizontal amount; positive scrolls right.
    #[serde(default)]
    pub dx: f64,
    /// Vertical amount; positive scrolls down.
    #[serde(default)]
    pub dy: f64,
    /// Wheel clicks (whole numbers) or smooth pixels.
    #[serde(default)]
    pub unit: ScrollUnit,
}

/// The most wheel clicks or pixels in one call.
const MAX_SCROLL: f64 = 10_000.0;

impl PointerScrollArgs {
    /// Where to scroll, if the caller said.
    pub fn spot(&self) -> Result<Option<Spot>> {
        match (self.x, self.y, &self.element) {
            (None, None, None) if self.shot_id.is_none() => Ok(None),
            (Some(_), None, None) | (None, Some(_), None) => bad("give both x and y, or neither"),
            (None, None, None) => bad("shot_id goes with x and y"),
            (x, y, element) => spot(x, y, self.shot_id, element.as_ref()).map(Some),
        }
    }

    pub fn amount(&self) -> Result<Scroll> {
        scroll_amount(self.dx, self.dy, self.unit)
    }
}

/// Checks a scroll amount and turns it into what the input code takes. Recipes use it too.
pub fn scroll_amount(dx: f64, dy: f64, unit: ScrollUnit) -> Result<Scroll> {
    if !dx.is_finite() || !dy.is_finite() || dx.abs() > MAX_SCROLL || dy.abs() > MAX_SCROLL {
        return bad(format!(
            "dx and dy must be between -{MAX_SCROLL} and {MAX_SCROLL}"
        ));
    }
    if dx == 0.0 && dy == 0.0 {
        return bad("dx and dy are both 0, so there is nothing to scroll");
    }
    match unit {
        ScrollUnit::Pixels => Ok(Scroll::Pixels { dx, dy }),
        ScrollUnit::Steps if dx.fract() == 0.0 && dy.fract() == 0.0 => Ok(Scroll::Steps {
            dx: dx as i32,
            dy: dy as i32,
        }),
        ScrollUnit::Steps => bad("steps are whole wheel clicks; use unit pixels for fractions"),
    }
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum MethodArg {
    #[default]
    Auto,
    Keys,
    Paste,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TypeTextArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// What to type. Keys take about 10 ms per character; paste is instant.
    pub text: String,
    /// auto: keys if the layout has every character, else paste.
    #[serde(default)]
    pub method: MethodArg,
    /// Paste with ctrl+shift+v, for terminals.
    #[serde(default)]
    pub terminal: bool,
}

impl TypeTextArgs {
    pub fn options(&self) -> TypeOptions {
        TypeOptions {
            method: match self.method {
                MethodArg::Auto => TypeMethod::Auto,
                MethodArg::Keys => TypeMethod::Keys,
                MethodArg::Paste => TypeMethod::Paste,
            },
            terminal: self.terminal,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PressKeyArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// A key or chord: Return, Escape, F5, ctrl+shift+s, alt+Tab.
    pub key: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RegionArg {
    /// Logical pixels from the left.
    pub x: i32,
    /// Logical pixels from the top.
    pub y: i32,
    #[schemars(range(min = 1))]
    pub width: i32,
    #[schemars(range(min = 1))]
    pub height: i32,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ScreenshotArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Monitor index from desktop_status. Default: the primary monitor.
    pub monitor: Option<usize>,
    /// Capture this window only.
    pub window_id: Option<u64>,
    /// Capture this part of a monitor only (not with window_id).
    pub region: Option<RegionArg>,
    /// Wait until the screen stops changing (at most 1 s).
    #[serde(default = "yes")]
    pub settle: bool,
    /// Keep full resolution. Default: long side at most 1568 px.
    #[serde(default)]
    pub full: bool,
}

impl ScreenshotArgs {
    pub fn options(&self) -> ScreenshotOptions {
        ScreenshotOptions {
            monitor: self.monitor,
            window: self.window_id,
            region: self
                .region
                .as_ref()
                .map(|r| Rect::new(r.x, r.y, r.width, r.height)),
            settle: self.settle,
            full: self.full,
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordStartArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Monitor index from desktop_status. Default: the primary monitor.
    pub monitor: Option<usize>,
    /// New file, an absolute path. Default: a new file in ~/Videos/gnome-desktop-mcp/.
    pub path: Option<String>,
    /// Frames per second.
    #[serde(default = "default_fps")]
    #[schemars(range(min = 1, max = 60))]
    pub fps: u32,
    /// Seconds after which the recording stops by itself.
    #[serde(default = "default_max_duration")]
    #[schemars(range(min = 1.0, max = 3600.0))]
    pub max_duration: f64,
}

impl RecordStartArgs {
    pub fn options(&self) -> Result<RecordOptions> {
        let path = match &self.path {
            Some(path) if !path.starts_with('/') => return bad("path must be an absolute path"),
            Some(path) => Some(PathBuf::from(path)),
            None => None,
        };
        if !(1.0..=3600.0).contains(&self.max_duration) {
            return bad("max_duration must be between 1 and 3600 seconds");
        }
        Ok(RecordOptions {
            monitor: self.monitor,
            path,
            fps: self.fps,
            max_duration: seconds("max_duration", self.max_duration, 3600.0)?,
        })
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RecordStopArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Id from record_start.
    pub recording_id: String,
    /// Sample frames to return, evenly spaced, 0 to 12.
    #[serde(default = "default_frames")]
    #[schemars(range(min = 0, max = 12))]
    pub frames: usize,
}

impl RecordStopArgs {
    /// Checked before the desktop is looked up, like the other arguments.
    pub fn check(&self) -> Result<()> {
        if self.frames > crate::capture::record::MAX_SAMPLES {
            return bad("frames must be between 0 and 12");
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WaitForArgs {
    /// Id from desktop_open.
    pub desktop_id: String,
    /// Wait for a window whose title contains this (ignoring case).
    pub window_title: Option<String>,
    /// Wait for a window with this app id (ignoring case), such as org.gnome.TextEditor.
    pub window_app_id: Option<String>,
    /// Wait until the monitor showed no new frame for this many milliseconds.
    #[schemars(range(min = 1, max = 25000))]
    pub still_ms: Option<u64>,
    /// Wait until the window with this id is gone.
    pub window_gone: Option<u64>,
    /// Wait until an element with these filters (window_id, role, name, text) is showing.
    pub element_appears: Option<ElementArg>,
    /// Wait until this element (id, or filters) is not showing any more.
    pub element_gone: Option<ElementArg>,
    /// Wait until the text of an element contains a string.
    pub element_text: Option<ElementTextArg>,
    /// Monitor index for still_ms. Default: the primary monitor.
    pub monitor: Option<usize>,
    /// Seconds to wait at most, 0 to 25.
    #[serde(default = "default_timeout")]
    #[schemars(range(min = 0.0, max = 25.0))]
    pub timeout: f64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ElementTextArg {
    /// Id or filters. If several match, one of them is enough.
    pub element: ElementArg,
    /// What its text must contain, ignoring case.
    pub contains: String,
}

impl WaitForArgs {
    pub fn timeout(&self) -> Result<Duration> {
        seconds("timeout", self.timeout, wait::MAX_TIMEOUT.as_secs_f64())
    }

    /// Exactly one condition: a window, stillness, or something about an element.
    pub fn condition(&self) -> Result<Condition> {
        let window = self.window_title.is_some() || self.window_app_id.is_some();
        let given = [
            window,
            self.still_ms.is_some(),
            self.window_gone.is_some(),
            self.element_appears.is_some(),
            self.element_gone.is_some(),
            self.element_text.is_some(),
        ];
        match given.iter().filter(|g| **g).count() {
            0 => {
                return bad(
                    "give a condition: window_title, window_app_id, still_ms, window_gone, element_appears, element_gone or element_text",
                );
            }
            1 => {}
            _ => return bad("give one condition only"),
        }
        if self.monitor.is_some() && self.still_ms.is_none() {
            return bad("monitor only goes with still_ms");
        }
        if let Some(ms) = self.still_ms {
            return Ok(Condition::Still {
                monitor: self.monitor,
                quiet: Duration::from_millis(ms),
            });
        }
        if let Some(window_id) = self.window_gone {
            return Ok(Condition::WindowGone { window_id });
        }
        if let Some(element) = &self.element_appears {
            return match element.target()? {
                Target::Query(query) => Ok(Condition::ElementAppears(query)),
                Target::Id(_) => bad("element_appears takes filters, not an id"),
            };
        }
        if let Some(element) = &self.element_gone {
            return Ok(Condition::ElementGone(element.target()?));
        }
        if let Some(text) = &self.element_text {
            return Ok(Condition::ElementText {
                target: text.element.target()?,
                contains: text.contains.clone(),
            });
        }
        Ok(Condition::Window {
            title: self.window_title.clone(),
            app_id: self.window_app_id.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn parse<T: for<'de> Deserialize<'de>>(value: serde_json::Value) -> T {
        serde_json::from_value(value).expect("arguments parse")
    }

    fn fails<T: for<'de> Deserialize<'de> + std::fmt::Debug>(value: serde_json::Value) -> String {
        serde_json::from_value::<T>(value).unwrap_err().to_string()
    }

    #[test]
    fn sizes_are_width_x_height() {
        assert_eq!(parse_size("1280x800").unwrap(), (1280, 800));
        assert_eq!(parse_size("1920X1080").unwrap(), (1920, 1080));
        for bad in [
            "",
            "1280",
            "x800",
            "1280x",
            "-1x5",
            "1280x800x2",
            "1e3x5",
            "axb",
            "99999999999x5",
        ] {
            assert_eq!(
                parse_size(bad).unwrap_err().code(),
                "invalid_argument",
                "{bad:?}"
            );
        }
    }

    #[test]
    fn opening_with_no_arguments_gives_the_defaults() {
        let args: DesktopOpenArgs = parse(json!({}));
        assert_eq!(args.options().unwrap(), DesktopOptions::default());
    }

    #[test]
    fn open_arguments_become_options() {
        let args: DesktopOpenArgs = parse(json!({
            "size": "1024x768", "scale": 2, "layouts": ["rs+latin", "us"],
            "env": {"LANG": "C.UTF-8", "A": "b"}, "notifications": true,
        }));
        let options = args.options().unwrap();
        assert_eq!(options.monitors, [(1024, 768)]);
        assert_eq!(options.scale, 2.0);
        assert_eq!(options.keyboard_layouts, ["rs+latin", "us"]);
        assert_eq!(
            options.env,
            [
                ("A".to_owned(), "b".to_owned()),
                ("LANG".to_owned(), "C.UTF-8".to_owned())
            ]
        );
        assert!(options.notifications);
    }

    #[test]
    fn live_mode_takes_no_settings_of_a_private_desktop() {
        let live: DesktopOpenArgs = parse(json!({"mode": "live"}));
        assert_eq!(live.plan().unwrap(), OpenPlan::Live);
        for name in ["size", "scale", "env", "layouts", "notifications"] {
            let value = match name {
                "size" => json!("1x1"),
                "scale" => json!(1),
                "env" => json!({}),
                "layouts" => json!(["us"]),
                _ => json!(false),
            };
            let args: DesktopOpenArgs = parse(json!({"mode": "live", name: value}));
            let e = args.plan().unwrap_err();
            assert_eq!(e.code(), "invalid_argument", "{name}");
            assert!(e.to_string().contains(name), "{e}");
        }
    }

    #[test]
    fn the_default_mode_is_isolated() {
        let args: DesktopOpenArgs = parse(json!({}));
        assert_eq!(args.mode(), OpenMode::Isolated);
        assert_eq!(
            args.plan().unwrap(),
            OpenPlan::Isolated(DesktopOptions::default())
        );
        let explicit: DesktopOpenArgs = parse(json!({"mode": "isolated"}));
        assert_eq!(explicit.mode(), OpenMode::Isolated);
        let bad: std::result::Result<DesktopOpenArgs, serde_json::Error> =
            serde_json::from_value(json!({"mode": "remote"}));
        assert!(bad.is_err());
    }

    #[test]
    fn bad_open_arguments_are_invalid_arguments() {
        for value in [
            json!({"size": "big"}),
            json!({"size": "10x10"}),
            json!({"scale": 9}),
            json!({"layouts": []}),
            json!({"layouts": ["us; rm"]}),
            json!({"env": {"WAYLAND_DISPLAY": "wayland-0"}}),
            json!({"env": {"DBUS_SESSION_BUS_ADDRESS": "unix:path=/run/user/1000/bus"}}),
        ] {
            let args: DesktopOpenArgs = parse(value.clone());
            assert_eq!(
                args.options().unwrap_err().code(),
                "invalid_argument",
                "{value}"
            );
        }
    }

    #[test]
    fn unknown_and_missing_fields_are_named() {
        let message = fails::<PointerMoveArgs>(json!({"desktop_id": "d", "x": 1, "y": 2, "z": 3}));
        assert!(message.contains("unknown field `z`"), "{message}");
        // A lone x parses, and is refused when the point is worked out.
        let half: PointerMoveArgs = parse(json!({"desktop_id": "d", "x": 1}));
        assert!(
            half.spot()
                .unwrap_err()
                .to_string()
                .contains("both x and y")
        );
        let message = fails::<PointerMoveArgs>(json!({"desktop_id": "d", "x": "1", "y": 2}));
        assert!(message.contains("invalid type: string"), "{message}");
        let message = fails::<PointerClickArgs>(
            json!({"desktop_id": "d", "x": 1, "y": 2, "button": "fourth"}),
        );
        assert!(message.contains("unknown variant `fourth`"), "{message}");
        assert!(message.contains("`left`"), "{message}");
    }

    #[test]
    fn launching_needs_exactly_one_of_app_id_and_command() {
        let target = |v| parse::<AppLaunchArgs>(v).target();
        assert_eq!(
            target(json!({"desktop_id": "d", "app_id": "org.gnome.TextEditor"})).unwrap(),
            AppTarget::Id("org.gnome.TextEditor".into())
        );
        assert_eq!(
            target(json!({"desktop_id": "d", "command": ["sh", "-c", "true"]})).unwrap(),
            AppTarget::Command(vec!["sh".into(), "-c".into(), "true".into()])
        );
        for bad in [
            json!({"desktop_id": "d"}),
            json!({"desktop_id": "d", "app_id": "a", "command": ["b"]}),
            json!({"desktop_id": "d", "command": []}),
            json!({"desktop_id": "d", "command": [""]}),
        ] {
            assert_eq!(
                target(bad.clone()).unwrap_err().code(),
                "invalid_argument",
                "{bad}"
            );
        }
        let args: AppLaunchArgs = parse(json!({"desktop_id": "d", "app_id": "a", "cwd": "rel"}));
        assert!(args.cwd().is_err());
        let args: AppLaunchArgs = parse(json!({"desktop_id": "d", "app_id": "a", "cwd": "/tmp"}));
        assert_eq!(args.cwd().unwrap(), Some(PathBuf::from("/tmp")));
    }

    #[test]
    fn clicks_have_defaults_and_limits() {
        let args: PointerClickArgs = parse(json!({"desktop_id": "d", "x": 1, "y": 2}));
        assert_eq!(args.count().unwrap(), 1);
        assert!(matches!(Button::from(args.button), Button::Left));
        assert!(args.modifiers().is_empty());
        let args: PointerClickArgs = parse(json!({
            "desktop_id": "d", "x": 1, "y": 2, "count": 2, "button": "right",
            "modifiers": ["ctrl", "shift"],
        }));
        assert_eq!(args.count().unwrap(), 2);
        assert_eq!(args.modifiers(), [Modifier::Ctrl, Modifier::Shift]);
        for count in [0, 4] {
            let args: PointerClickArgs =
                parse(json!({"desktop_id": "d", "x": 1, "y": 2, "count": count}));
            assert!(args.count().is_err());
        }
    }

    #[test]
    fn durations_are_seconds_within_limits() {
        let ok: PointerMoveArgs =
            parse(json!({"desktop_id": "d", "x": 1, "y": 2, "duration": 1.5}));
        assert_eq!(ok.duration().unwrap(), Some(Duration::from_millis(1500)));
        let none: PointerMoveArgs = parse(json!({"desktop_id": "d", "x": 1, "y": 2}));
        assert_eq!(none.duration().unwrap(), None);
        for bad in [-1.0, 30.5, 1e9] {
            let args: PointerMoveArgs =
                parse(json!({"desktop_id": "d", "x": 1, "y": 2, "duration": bad}));
            assert!(args.duration().is_err(), "{bad}");
        }
        let drag: PointerDragArgs = parse(json!({
            "desktop_id": "d", "from": {"x": 1, "y": 2}, "to": {"x": 3, "y": 4},
        }));
        assert_eq!(drag.duration().unwrap(), Duration::from_millis(500));
    }

    #[test]
    fn scrolling_needs_both_coordinates_or_none_and_a_real_amount() {
        let scroll = |v| parse::<PointerScrollArgs>(v);
        let args = scroll(json!({"desktop_id": "d", "dy": 3}));
        assert_eq!(args.spot().unwrap(), None);
        assert_eq!(args.amount().unwrap(), Scroll::Steps { dx: 0, dy: 3 });
        let args = scroll(json!({"desktop_id": "d", "x": 5, "y": 6, "dx": -2, "dy": 1.0}));
        assert_eq!(
            args.spot().unwrap(),
            Some(Spot::Point {
                x: 5.0,
                y: 6.0,
                shot_id: None
            })
        );
        assert_eq!(args.amount().unwrap(), Scroll::Steps { dx: -2, dy: 1 });
        let args = scroll(json!({"desktop_id": "d", "dy": 12.5, "unit": "pixels"}));
        assert_eq!(args.amount().unwrap(), Scroll::Pixels { dx: 0.0, dy: 12.5 });
        assert!(
            scroll(json!({"desktop_id": "d", "x": 5, "dy": 1}))
                .spot()
                .is_err()
        );
        assert!(
            scroll(json!({"desktop_id": "d", "shot_id": 3, "dy": 1}))
                .spot()
                .is_err()
        );
        assert!(
            scroll(json!({"desktop_id": "d", "dy": 1.5}))
                .amount()
                .is_err()
        );
        assert!(scroll(json!({"desktop_id": "d"})).amount().is_err());
        assert!(
            scroll(json!({"desktop_id": "d", "dy": 1e6}))
                .amount()
                .is_err()
        );
    }

    #[test]
    fn typing_maps_method_and_terminal() {
        let args: TypeTextArgs = parse(json!({"desktop_id": "d", "text": "čćž"}));
        assert_eq!(args.options().method, TypeMethod::Auto);
        assert!(!args.options().terminal);
        let args: TypeTextArgs =
            parse(json!({"desktop_id": "d", "text": "x", "method": "paste", "terminal": true}));
        assert_eq!(args.options().method, TypeMethod::Paste);
        assert!(args.options().terminal);
    }

    #[test]
    fn screenshots_map_their_options() {
        let args: ScreenshotArgs = parse(json!({"desktop_id": "d"}));
        let options = args.options();
        assert!(options.settle && !options.full);
        assert_eq!(options.region, None);
        let args: ScreenshotArgs = parse(json!({
            "desktop_id": "d", "monitor": 1, "settle": false, "full": true,
            "region": {"x": 1, "y": 2, "width": 30, "height": 40},
        }));
        let options = args.options();
        assert_eq!(options.monitor, Some(1));
        assert_eq!(options.region, Some(Rect::new(1, 2, 30, 40)));
        assert!(!options.settle && options.full);
    }

    #[test]
    fn recordings_need_absolute_paths_and_sane_limits() {
        let args: RecordStartArgs = parse(json!({"desktop_id": "d"}));
        let options = args.options().unwrap();
        assert_eq!(
            (options.fps, options.max_duration),
            (30, Duration::from_secs(600))
        );
        assert_eq!(options.path, None);
        let args: RecordStartArgs = parse(
            json!({"desktop_id": "d", "path": "/tmp/a.webm", "fps": 10, "max_duration": 2.5}),
        );
        let options = args.options().unwrap();
        assert_eq!(options.path, Some(PathBuf::from("/tmp/a.webm")));
        assert_eq!(options.max_duration, Duration::from_millis(2500));
        for bad in [
            json!({"path": "a.webm"}),
            json!({"max_duration": 0}),
            json!({"max_duration": 7200}),
        ] {
            let mut value = json!({"desktop_id": "d"});
            value
                .as_object_mut()
                .unwrap()
                .extend(bad.as_object().unwrap().clone());
            let args: RecordStartArgs = parse(value.clone());
            assert!(args.options().is_err(), "{value}");
        }
        let stop: RecordStopArgs = parse(json!({"desktop_id": "d", "recording_id": "r"}));
        assert_eq!(stop.frames, 6);
        assert!(stop.check().is_ok());
        let too_many: RecordStopArgs =
            parse(json!({"desktop_id": "d", "recording_id": "r", "frames": 13}));
        assert!(too_many.check().is_err());
    }

    #[test]
    fn waiting_takes_exactly_one_condition() {
        let wait = |v| parse::<WaitForArgs>(v);
        let args = wait(json!({"desktop_id": "d", "window_title": "Editor"}));
        assert_eq!(
            args.condition().unwrap(),
            Condition::Window {
                title: Some("Editor".into()),
                app_id: None
            }
        );
        assert_eq!(args.timeout().unwrap(), Duration::from_secs(10));
        let args = wait(
            json!({"desktop_id": "d", "window_app_id": "a", "window_title": "t", "timeout": 25}),
        );
        assert!(matches!(
            args.condition().unwrap(),
            Condition::Window {
                title: Some(_),
                app_id: Some(_)
            }
        ));
        assert_eq!(args.timeout().unwrap(), Duration::from_secs(25));
        let args = wait(json!({"desktop_id": "d", "still_ms": 300, "monitor": 1}));
        assert_eq!(
            args.condition().unwrap(),
            Condition::Still {
                monitor: Some(1),
                quiet: Duration::from_millis(300)
            }
        );
        for bad in [
            json!({"desktop_id": "d"}),
            json!({"desktop_id": "d", "window_title": "t", "still_ms": 5}),
            json!({"desktop_id": "d", "window_title": "t", "monitor": 0}),
        ] {
            assert!(wait(bad.clone()).condition().is_err(), "{bad}");
        }
        assert!(
            wait(json!({"desktop_id": "d", "still_ms": 5, "timeout": 26}))
                .timeout()
                .is_err()
        );
        assert!(
            wait(json!({"desktop_id": "d", "still_ms": 5, "timeout": -1}))
                .timeout()
                .is_err()
        );
    }
    fn query(role: &str, name: &str) -> Query {
        Query {
            role: Some(role.into()),
            name: Some(name.into()),
            ..Default::default()
        }
    }

    #[test]
    fn an_element_is_an_id_or_filters_never_both() {
        let by_id: ElementArg = parse(json!({"id": "abc"}));
        assert_eq!(by_id.target().unwrap(), Target::Id("abc".into()));
        let by_query: ElementArg = parse(json!({"role": "push button", "name": "Save"}));
        assert_eq!(
            by_query.target().unwrap(),
            Target::Query(query("push button", "Save"))
        );
        for bad in [
            json!({}),
            json!({"window_id": 3}),
            json!({"id": "abc", "name": "Save"}),
            json!({"id": ""}),
            json!({"role": "no such role"}),
        ] {
            let arg: ElementArg = parse(bad.clone());
            assert_eq!(
                arg.target().unwrap_err().code(),
                "invalid_argument",
                "{bad}"
            );
        }
        assert!(fails::<ElementArg>(json!({"nam": "x"})).contains("nam"));
    }

    #[test]
    fn ui_find_needs_a_filter_and_a_sensible_limit() {
        let args: UiFindArgs = parse(json!({"desktop_id": "d", "role": "button"}));
        assert!(args.check().is_ok());
        assert_eq!(
            args.options(),
            FindOptions {
                include_hidden: false,
                limit: 20
            }
        );
        let args: UiFindArgs = parse(json!({"desktop_id": "d", "window_id": 4}));
        assert!(args.check().is_ok(), "a window alone is a filter");
        for bad in [
            json!({"desktop_id": "d"}),
            json!({"desktop_id": "d", "role": "button", "limit": 0}),
            json!({"desktop_id": "d", "role": "button", "limit": 101}),
            json!({"desktop_id": "d", "role": "no such role"}),
            json!({"desktop_id": "d", "name": ""}),
        ] {
            let args: UiFindArgs = parse(bad.clone());
            assert_eq!(
                args.check().unwrap_err().code(),
                "invalid_argument",
                "{bad}"
            );
        }
        let args: UiFindArgs =
            parse(json!({"desktop_id": "d", "text": "hi", "include_hidden": true, "limit": 100}));
        assert_eq!(args.query().text.as_deref(), Some("hi"));
        assert!(args.options().include_hidden);
    }

    #[test]
    fn pointer_tools_take_a_point_or_an_element() {
        let click: PointerClickArgs = parse(json!({"desktop_id": "d", "x": 1, "y": 2}));
        assert_eq!(
            click.spot().unwrap(),
            Spot::Point {
                x: 1.0,
                y: 2.0,
                shot_id: None
            }
        );
        let click: PointerClickArgs =
            parse(json!({"desktop_id": "d", "element": {"role": "button", "name": "ok"}}));
        assert_eq!(
            click.spot().unwrap(),
            Spot::Element(Target::Query(query("button", "ok")))
        );
        for bad in [
            json!({"desktop_id": "d"}),
            json!({"desktop_id": "d", "x": 1}),
            json!({"desktop_id": "d", "x": 1, "y": 2, "element": {"id": "a"}}),
            json!({"desktop_id": "d", "shot_id": 1, "element": {"id": "a"}}),
        ] {
            let click: PointerClickArgs = parse(bad.clone());
            assert_eq!(
                click.spot().unwrap_err().code(),
                "invalid_argument",
                "{bad}"
            );
        }
        let moved: PointerMoveArgs =
            parse(json!({"desktop_id": "d", "element": {"id": "a"}, "duration": 1}));
        assert_eq!(moved.spot().unwrap(), Spot::Element(Target::Id("a".into())));
    }

    #[test]
    fn the_ends_of_a_drag_can_be_points_or_elements_and_the_shot_stays_with_points() {
        let drag: PointerDragArgs = parse(json!({
            "desktop_id": "d",
            "from": {"element": {"role": "label", "name": "drag source"}},
            "to": {"x": 5, "y": 6},
            "shot_id": 9,
        }));
        let (from, to) = drag.spots().unwrap();
        assert_eq!(
            from,
            Spot::Element(Target::Query(query("label", "drag source")))
        );
        assert_eq!(
            to,
            Spot::Point {
                x: 5.0,
                y: 6.0,
                shot_id: Some(9)
            }
        );
        let drag: PointerDragArgs = parse(json!({
            "desktop_id": "d", "from": {"x": 1}, "to": {"x": 5, "y": 6},
        }));
        assert_eq!(drag.spots().unwrap_err().code(), "invalid_argument");
    }

    #[test]
    fn scrolling_can_aim_at_an_element() {
        let scroll: PointerScrollArgs =
            parse(json!({"desktop_id": "d", "element": {"role": "list"}, "dy": 3}));
        assert_eq!(
            scroll.spot().unwrap(),
            Some(Spot::Element(Target::Query(Query {
                role: Some("list".into()),
                ..Default::default()
            })))
        );
        let scroll: PointerScrollArgs =
            parse(json!({"desktop_id": "d", "x": 1, "y": 1, "element": {"role": "list"}}));
        assert_eq!(scroll.spot().unwrap_err().code(), "invalid_argument");
    }

    #[test]
    fn waiting_for_elements_and_windows_takes_exactly_one_condition() {
        let wait = |value: serde_json::Value| -> Result<Condition> {
            parse::<WaitForArgs>(value).condition()
        };
        assert_eq!(
            wait(json!({"desktop_id": "d", "window_gone": 7})).unwrap(),
            Condition::WindowGone { window_id: 7 }
        );
        assert_eq!(
            wait(json!({"desktop_id": "d", "element_appears": {"role": "button", "name": "ok"}}))
                .unwrap(),
            Condition::ElementAppears(query("button", "ok"))
        );
        assert_eq!(
            wait(json!({"desktop_id": "d", "element_gone": {"id": "x"}})).unwrap(),
            Condition::ElementGone(Target::Id("x".into()))
        );
        assert_eq!(
            wait(json!({
                "desktop_id": "d",
                "element_text": {"element": {"role": "label"}, "contains": "done"},
            }))
            .unwrap(),
            Condition::ElementText {
                target: Target::Query(Query {
                    role: Some("label".into()),
                    ..Default::default()
                }),
                contains: "done".into(),
            }
        );
        for bad in [
            json!({"desktop_id": "d"}),
            json!({"desktop_id": "d", "window_gone": 1, "still_ms": 5}),
            json!({"desktop_id": "d", "window_gone": 1, "window_title": "a"}),
            json!({"desktop_id": "d", "element_appears": {"id": "x"}}),
            json!({"desktop_id": "d", "element_appears": {}}),
            json!({"desktop_id": "d", "window_gone": 1, "monitor": 0}),
        ] {
            assert_eq!(
                wait(bad.clone()).unwrap_err().code(),
                "invalid_argument",
                "{bad}"
            );
        }
    }
}
