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

impl Monitor {
    pub fn contains(&self, x: f64, y: f64) -> bool {
        x >= f64::from(self.x)
            && y >= f64::from(self.y)
            && x < f64::from(self.x + self.width)
            && y < f64::from(self.y + self.height)
    }

    /// Converts logical desktop pixels to the pixels of this monitor's stream.
    pub fn to_stream(&self, x: f64, y: f64) -> (f64, f64) {
        (
            (x - f64::from(self.x)) * self.stream_scale,
            (y - f64::from(self.y)) * self.stream_scale,
        )
    }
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
    for (x, y, scale, _transform, primary, specs, _) in logical {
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
        let (width, height, stream_scale) = if layout_mode == LAYOUT_MODE_PHYSICAL {
            (current.1, current.2, 1.0)
        } else {
            (
                (f64::from(current.1) / scale).round() as i32,
                (f64::from(current.2) / scale).round() as i32,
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
}
