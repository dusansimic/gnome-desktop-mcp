//! `org.gnome.Mutter.DisplayConfig.GetCurrentState` and the monitor geometry derived from it.

use std::collections::HashMap;

use zbus::OwnedVariant;
use zbus::proxy;

use crate::error::{Error, Result};

type Props = HashMap<String, OwnedVariant>;
type Spec = (String, String, String, String);
/// id, width, height, refresh rate, preferred scale, supported scales, properties
type Mode = (String, i32, i32, f64, f64, Vec<f64>, Props);
type PhysicalMonitor = (Spec, Vec<Mode>, Props);
/// x, y, scale, transform, primary, monitors, properties
type LogicalMonitor = (i32, i32, f64, u32, bool, Vec<Spec>, Props);

#[proxy(
    interface = "org.gnome.Mutter.DisplayConfig",
    default_service = "org.gnome.Mutter.DisplayConfig",
    default_path = "/org/gnome/Mutter/DisplayConfig"
)]
pub trait DisplayConfig {
    fn get_current_state(
        &self,
    ) -> zbus::Result<(u32, Vec<PhysicalMonitor>, Vec<LogicalMonitor>, Props)>;

    /// Emitted when monitors are added, removed or configured differently. It is also
    /// emitted for changes that do not touch the layout, so callers compare before they act.
    #[zbus(signal)]
    fn monitors_changed(&self) -> zbus::Result<()>;
}

pub type State = (u32, Vec<PhysicalMonitor>, Vec<LogicalMonitor>, Props);

/// One monitor in logical desktop pixels, with (0,0) at the top left of the desktop.
#[derive(Debug, Clone, PartialEq)]
pub struct Monitor {
    pub connector: String,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub scale: f64,
    pub primary: bool,
    /// Stream pixels per logical pixel. Mutter divides stream coordinates by the scale only
    /// when the layout mode is "logical"; in "physical" mode they are the same as logical.
    pub stream_scale: f64,
}

const LAYOUT_MODE_PHYSICAL: u32 = 2;

/// Whether a `transform` of the D-Bus API turns the monitor by 90 or 270 degrees, so that
/// its width and height swap. The values are those of `MtkMonitorTransform`: 0 to 3 are the
/// rotations (normal, 90, 180, 270), 4 to 7 the same rotations after a flip.
fn is_rotated(transform: u32) -> bool {
    transform % 2 == 1
}

impl Monitor {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= f64::from(self.x)
            && y >= f64::from(self.y)
            && x < f64::from(self.x + self.width)
            && y < f64::from(self.y + self.height)
    }

    /// Takes the layout rectangle that Mutter reports with the stream of this monitor. It is
    /// the rectangle the stream itself is mapped to, so it is the better source than a size
    /// worked out from the mode, which depends on the rounding rules of Mutter.
    #[must_use]
    pub fn with_layout(mut self, position: (i32, i32), size: (i32, i32)) -> Self {
        (self.x, self.y) = position;
        (self.width, self.height) = size;
        self
    }

    /// Converts logical desktop pixels to the pixels of this monitor's stream.
    pub fn to_stream(&self, x: f64, y: f64) -> (f64, f64) {
        (
            (x - f64::from(self.x)) * self.stream_scale,
            (y - f64::from(self.y)) * self.stream_scale,
        )
    }
}

/// What differs between the monitors a desktop was opened with and the monitors now, in
/// words for the caller, or `None` if they are the same. `now` is the error text if the
/// monitors could not be read: a layout that cannot be checked is not trusted.
pub fn describe_change(
    opened: &[Monitor],
    now: std::result::Result<&[Monitor], String>,
) -> Option<String> {
    let now = match now {
        Ok(now) => now,
        Err(e) => return Some(format!("the monitors could not be read again ({e})")),
    };
    let mut changes = Vec::new();
    for old in opened {
        match now.iter().find(|m| m.connector == old.connector) {
            None => changes.push(format!("monitor {} was removed", old.connector)),
            Some(new) if new != old => changes.push(format!(
                "monitor {} changed from {}x{} at ({}, {}) with scale {} to {}x{} at ({}, {}) with scale {}",
                old.connector,
                old.width,
                old.height,
                old.x,
                old.y,
                old.scale,
                new.width,
                new.height,
                new.x,
                new.y,
                new.scale
            )),
            Some(_) => {}
        }
    }
    for new in now {
        if !opened.iter().any(|m| m.connector == new.connector) {
            changes.push(format!("monitor {} was added", new.connector));
        }
    }
    (!changes.is_empty()).then(|| changes.join("; "))
}

/// The monitor under a logical point, if any.
pub fn monitor_at(monitors: &[Monitor], x: f64, y: f64) -> Option<&Monitor> {
    monitors.iter().find(|m| m.contains(x, y))
}

pub async fn current_monitors(conn: &zbus::Connection) -> Result<Vec<Monitor>> {
    let proxy = DisplayConfigProxy::new(conn).await?;
    let state = crate::error::within(
        "GetCurrentState",
        crate::error::CALL_TIMEOUT,
        proxy.get_current_state(),
    )
    .await?;
    monitors_from_state(&state)
}

pub fn monitors_from_state(state: &State) -> Result<Vec<Monitor>> {
    let (_serial, physical, logical, props) = state;
    let layout_mode = props
        .get("layout-mode")
        .and_then(|v| u32::try_from(v).ok())
        .unwrap_or(1);
    let mut monitors = Vec::new();
    for (x, y, scale, transform, primary, specs, _) in logical {
        let Some(spec) = specs.first() else { continue };
        let connector = &spec.0;
        let current = physical
            .iter()
            .find(|(s, _, _)| &s.0 == connector)
            .and_then(|(_, modes, _)| {
                modes.iter().find(|m| {
                    m.6.get("is-current")
                        .and_then(|v| bool::try_from(v).ok())
                        .unwrap_or(false)
                })
            })
            .ok_or_else(|| {
                Error::StartupFailed(format!("monitor {connector} has no current mode"))
            })?;
        // A monitor turned by 90 or 270 degrees shows the mode on its side.
        let (mode_w, mode_h) = if is_rotated(*transform) {
            (current.2, current.1)
        } else {
            (current.1, current.2)
        };
        let (width, height, stream_scale) = if layout_mode == LAYOUT_MODE_PHYSICAL {
            (mode_w, mode_h, 1.0)
        } else {
            (
                (f64::from(mode_w) / scale).round() as i32,
                (f64::from(mode_h) / scale).round() as i32,
                *scale,
            )
        };
        monitors.push(Monitor {
            connector: connector.clone(),
            x: *x,
            y: *y,
            width,
            height,
            scale: *scale,
            primary: *primary,
            stream_scale,
        });
    }
    if monitors.is_empty() {
        return Err(Error::StartupFailed("the desktop has no monitors".into()));
    }
    Ok(monitors)
}

#[cfg(test)]
mod tests {
    use super::*;
    use zbus::Variant;

    fn current() -> Props {
        let mut p = Props::new();
        p.insert("is-current".into(), Variant::from(true).try_into().unwrap());
        p
    }

    fn state(layout_mode: u32, scale: f64) -> State {
        let spec = |c: &str| (c.to_owned(), "V".to_owned(), "P".to_owned(), "S".to_owned());
        let mode = |w, h| ("m".to_owned(), w, h, 60.0, 1.0, vec![1.0], current());
        let mut props = Props::new();
        props.insert(
            "layout-mode".into(),
            Variant::from(layout_mode).try_into().unwrap(),
        );
        (
            1,
            vec![
                (spec("Meta-0"), vec![mode(1280, 800)], Props::new()),
                (spec("Meta-1"), vec![mode(1024, 768)], Props::new()),
            ],
            vec![
                (0, 0, scale, 0, true, vec![spec("Meta-0")], Props::new()),
                (
                    (1280.0 / scale).round() as i32,
                    0,
                    1.0,
                    0,
                    false,
                    vec![spec("Meta-1")],
                    Props::new(),
                ),
            ],
            props,
        )
    }

    #[test]
    fn logical_layout_divides_by_scale() {
        let monitors = monitors_from_state(&state(1, 2.0)).unwrap();
        assert_eq!(monitors[0].width, 640);
        assert_eq!(monitors[0].height, 400);
        assert_eq!(monitors[0].stream_scale, 2.0);
        assert_eq!(monitors[1].x, 640);
        assert_eq!(monitors[1].width, 1024);
        assert_eq!(monitors[1].stream_scale, 1.0);
    }

    #[test]
    fn physical_layout_keeps_pixel_sizes_and_stream_scale_one() {
        let monitors = monitors_from_state(&state(2, 2.0)).unwrap();
        assert_eq!((monitors[0].width, monitors[0].height), (1280, 800));
        assert_eq!(monitors[0].stream_scale, 1.0);
        assert_eq!(monitors[0].scale, 2.0);
    }

    #[test]
    fn fractional_scale_rounds_the_logical_size() {
        let monitors = monitors_from_state(&state(1, 1.5)).unwrap();
        assert_eq!((monitors[0].width, monitors[0].height), (853, 533));
    }

    #[test]
    fn stream_coordinates_are_relative_to_the_monitor_and_scaled() {
        let monitors = monitors_from_state(&state(1, 2.0)).unwrap();
        assert_eq!(monitors[0].to_stream(320.0, 200.0), (640.0, 400.0));
        assert_eq!(monitors[1].to_stream(700.0, 10.0), (60.0, 10.0));
    }

    #[test]
    fn points_map_to_the_monitor_that_contains_them() {
        let monitors = monitors_from_state(&state(1, 2.0)).unwrap();
        assert_eq!(
            monitor_at(&monitors, 639.0, 399.0).unwrap().connector,
            "Meta-0"
        );
        assert_eq!(
            monitor_at(&monitors, 640.0, 0.0).unwrap().connector,
            "Meta-1"
        );
        assert!(monitor_at(&monitors, 640.0, 768.0).is_none());
        assert!(monitor_at(&monitors, -1.0, 0.0).is_none());
    }

    #[test]
    fn no_logical_monitor_is_an_error() {
        let mut s = state(1, 1.0);
        s.2.clear();
        assert_eq!(
            monitors_from_state(&s).unwrap_err().code(),
            "startup_failed"
        );
    }

    /// One monitor with the given mode, scale, transform and position.
    fn single(
        connector: &str,
        mode: (i32, i32),
        at: (i32, i32),
        scale: f64,
        transform: u32,
    ) -> (PhysicalMonitor, LogicalMonitor) {
        let spec = || {
            (
                connector.to_owned(),
                "V".to_owned(),
                "P".to_owned(),
                "S".to_owned(),
            )
        };
        (
            (
                spec(),
                vec![(
                    "m".to_owned(),
                    mode.0,
                    mode.1,
                    60.0,
                    1.0,
                    vec![1.0],
                    current(),
                )],
                Props::new(),
            ),
            (
                at.0,
                at.1,
                scale,
                transform,
                false,
                vec![spec()],
                Props::new(),
            ),
        )
    }

    fn state_of(layout_mode: u32, parts: Vec<(PhysicalMonitor, LogicalMonitor)>) -> State {
        let mut props = Props::new();
        props.insert(
            "layout-mode".into(),
            Variant::from(layout_mode).try_into().unwrap(),
        );
        let (physical, logical) = parts.into_iter().unzip();
        (1, physical, logical, props)
    }

    #[test]
    fn the_usual_fractional_scales_give_the_sizes_mutter_gives() {
        // 1920x1080 at 125, 150 and 175 percent, logical layout mode.
        for (scale, expected) in [(1.25, (1536, 864)), (1.5, (1280, 720)), (1.75, (1097, 617))] {
            let s = state_of(1, vec![single("A", (1920, 1080), (0, 0), scale, 0)]);
            let m = &monitors_from_state(&s).unwrap()[0];
            assert_eq!((m.width, m.height), expected, "scale {scale}");
            assert_eq!(m.stream_scale, scale);
            // The far corner of the stream is the far corner of the monitor.
            let (sx, sy) = m.to_stream(f64::from(m.width), f64::from(m.height));
            assert!((sx - 1920.0).abs() < scale, "{sx}");
            assert!((sy - 1080.0).abs() < scale, "{sy}");
        }
    }

    #[test]
    fn a_monitor_turned_by_90_or_270_degrees_swaps_width_and_height() {
        for transform in [1, 3, 5, 7] {
            let s = state_of(1, vec![single("A", (1920, 1080), (0, 0), 1.0, transform)]);
            let m = &monitors_from_state(&s).unwrap()[0];
            assert_eq!((m.width, m.height), (1080, 1920), "transform {transform}");
        }
        // A half turn and a flip alone keep the shape.
        for transform in [0, 2, 4, 6] {
            let s = state_of(1, vec![single("A", (1920, 1080), (0, 0), 1.0, transform)]);
            let m = &monitors_from_state(&s).unwrap()[0];
            assert_eq!((m.width, m.height), (1920, 1080), "transform {transform}");
        }
        // Rotation and scale work together: 1080x1920 at 150 percent is 720x1280.
        let s = state_of(1, vec![single("A", (1920, 1080), (0, 0), 1.5, 1)]);
        let m = &monitors_from_state(&s).unwrap()[0];
        assert_eq!((m.width, m.height), (720, 1280));
        // In the physical layout mode the rotated size is used as it is.
        let s = state_of(2, vec![single("A", (1920, 1080), (0, 0), 1.5, 3)]);
        let m = &monitors_from_state(&s).unwrap()[0];
        assert_eq!((m.width, m.height, m.stream_scale), (1080, 1920, 1.0));
    }

    #[test]
    fn monitors_left_of_and_above_the_primary_have_negative_origins() {
        let s = state_of(
            1,
            vec![
                single("Left", (1920, 1080), (-1280, -200), 1.5, 0),
                single("Main", (2560, 1440), (0, 0), 2.0, 0),
            ],
        );
        let monitors = monitors_from_state(&s).unwrap();
        assert_eq!(monitor_at(&monitors, -1.0, 0.0).unwrap().connector, "Left");
        assert_eq!(
            monitor_at(&monitors, -1280.0, -200.0).unwrap().connector,
            "Left"
        );
        assert!(monitor_at(&monitors, -1281.0, 0.0).is_none());
        assert!(monitor_at(&monitors, 0.0, -1.0).is_none());
        // The point (-1280, -200) is the first pixel of the left monitor's stream.
        assert_eq!(monitors[0].to_stream(-1280.0, -200.0), (0.0, 0.0));
        assert_eq!(
            monitors[0].to_stream(-1280.0 + 640.0, -200.0 + 360.0),
            (960.0, 540.0)
        );
        // On the main monitor a logical pixel is two stream pixels.
        assert_eq!(monitors[1].to_stream(100.0, 50.0), (200.0, 100.0));
    }

    #[test]
    fn mixed_scales_and_modes_keep_each_monitor_apart() {
        let s = state_of(
            1,
            vec![
                single("A", (3840, 2160), (0, 0), 2.0, 0),
                single("B", (1920, 1080), (1920, 0), 1.0, 0),
                single("C", (1366, 768), (3840, 0), 1.25, 0),
            ],
        );
        let monitors = monitors_from_state(&s).unwrap();
        let sizes: Vec<_> = monitors.iter().map(|m| (m.width, m.height)).collect();
        assert_eq!(sizes, [(1920, 1080), (1920, 1080), (1093, 614)]);
        assert_eq!(
            monitor_at(&monitors, 1919.0, 1079.0).unwrap().connector,
            "A"
        );
        assert_eq!(monitor_at(&monitors, 1920.0, 0.0).unwrap().connector, "B");
        assert_eq!(monitor_at(&monitors, 3840.0, 0.0).unwrap().connector, "C");
    }

    #[test]
    fn the_layout_of_a_stream_replaces_the_computed_rectangle() {
        let s = state_of(1, vec![single("A", (1920, 1080), (0, 0), 1.75, 0)]);
        let m = monitors_from_state(&s).unwrap().remove(0);
        // Mutter says the monitor is 1098 wide: that wins over the rounding done here.
        let m = m.with_layout((-5, 7), (1098, 617));
        assert_eq!((m.x, m.y, m.width, m.height), (-5, 7, 1098, 617));
        assert_eq!(m.scale, 1.75);
        assert_eq!(m.stream_scale, 1.75);
    }

    fn two() -> Vec<Monitor> {
        monitors_from_state(&state(1, 2.0)).unwrap()
    }

    #[test]
    fn the_same_monitors_are_no_change() {
        let monitors = two();
        assert_eq!(describe_change(&monitors, Ok(&monitors)), None);
        // A different order is no change either.
        let mut reversed = two();
        reversed.reverse();
        assert_eq!(describe_change(&monitors, Ok(&reversed)), None);
    }

    #[test]
    fn every_kind_of_change_is_described() {
        let opened = two();

        let mut gone = two();
        let removed = gone.pop().unwrap();
        let text = describe_change(&opened, Ok(&gone)).unwrap();
        assert!(
            text.contains(&format!("{} was removed", removed.connector)),
            "{text}"
        );

        let mut more = two();
        more.push(Monitor {
            connector: "Meta-9".into(),
            ..more[0].clone()
        });
        let text = describe_change(&opened, Ok(&more)).unwrap();
        assert!(text.contains("Meta-9 was added"), "{text}");

        let mut scaled = two();
        scaled[0].scale = 1.5;
        let text = describe_change(&opened, Ok(&scaled)).unwrap();
        assert!(
            text.contains("with scale 2 to") && text.contains("with scale 1.5"),
            "{text}"
        );

        let mut moved = two();
        moved[1].x += 10;
        assert!(
            describe_change(&opened, Ok(&moved))
                .unwrap()
                .contains("Meta-1 changed")
        );

        let mut primary = two();
        primary[0].primary = false;
        primary[1].primary = true;
        assert!(describe_change(&opened, Ok(&primary)).is_some());

        let text = describe_change(&opened, Err("no answer".into())).unwrap();
        assert!(
            text.contains("could not be read") && text.contains("no answer"),
            "{text}"
        );
    }
}
