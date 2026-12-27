//! Pointer geometry and timing that do not need a desktop.

use std::time::Duration;

/// Evdev button codes, which is what Mutter expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

impl Button {
    pub fn evdev(self) -> i32 {
        match self {
            Self::Left => 0x110,
            Self::Right => 0x111,
            Self::Middle => 0x112,
        }
    }
}

/// Time between pointer steps of a timed move or drag.
const STEP: Duration = Duration::from_millis(16);

/// Points of a straight move, ending exactly at `to`. The start is not included: the pointer
/// is already there. `None` or a zero duration is a single jump.
pub fn path(
    from: (f64, f64),
    to: (f64, f64),
    duration: Option<Duration>,
) -> (Vec<(f64, f64)>, Duration) {
    let steps = match duration {
        Some(d) if !d.is_zero() => (d.as_millis() / STEP.as_millis()).max(1) as usize,
        _ => return (vec![to], Duration::ZERO),
    };
    let pause = duration.unwrap_or_default() / steps as u32;
    let points = (1..=steps)
        .map(|i| {
            let t = i as f64 / steps as f64;
            (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t)
        })
        .collect();
    (points, pause)
}

/// Nudge so the Shell's integer pointer (it truncates) shows exactly the logical pixel we
/// asked for even when scaling by 1.5 and back leaves us a hair below it.
const EPSILON: f64 = 1e-3;

/// The pixel the Shell reports for a logical point.
pub fn expected_pixel(x: f64, y: f64) -> (i32, i32) {
    (x.floor() as i32, y.floor() as i32)
}

pub fn nudge(v: f64) -> f64 {
    v + EPSILON
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_are_evdev_codes() {
        assert_eq!(Button::Left.evdev(), 0x110);
        assert_eq!(Button::Right.evdev(), 0x111);
        assert_eq!(Button::Middle.evdev(), 0x112);
    }

    #[test]
    fn no_duration_is_one_jump() {
        assert_eq!(
            path((0.0, 0.0), (10.0, 20.0), None),
            (vec![(10.0, 20.0)], Duration::ZERO)
        );
        assert_eq!(
            path((0.0, 0.0), (1.0, 1.0), Some(Duration::ZERO)).0.len(),
            1
        );
    }

    #[test]
    fn timed_paths_interpolate_and_end_exactly_on_target() {
        let (points, pause) = path((0.0, 0.0), (100.0, 50.0), Some(Duration::from_millis(160)));
        assert_eq!(points.len(), 10);
        assert_eq!(points[0], (10.0, 5.0));
        assert_eq!(*points.last().unwrap(), (100.0, 50.0));
        assert_eq!(pause, Duration::from_millis(16));
        for pair in points.windows(2) {
            assert!(pair[1].0 > pair[0].0);
        }
    }

    #[test]
    fn very_short_durations_still_move_once() {
        let (points, _) = path((0.0, 0.0), (5.0, 5.0), Some(Duration::from_millis(3)));
        assert_eq!(points, vec![(5.0, 5.0)]);
    }

    #[test]
    fn total_time_matches_the_requested_duration() {
        let (points, pause) = path((0.0, 0.0), (9.0, 9.0), Some(Duration::from_millis(500)));
        let total = pause * points.len() as u32;
        assert!(total <= Duration::from_millis(500));
        assert!(total >= Duration::from_millis(490));
    }

    #[test]
    fn expected_pixel_truncates_like_the_shell() {
        assert_eq!(expected_pixel(640.0, 400.0), (640, 400));
        assert_eq!(expected_pixel(100.5, 200.9), (100, 200));
        assert_eq!(expected_pixel(nudge(640.0), nudge(400.0)), (640, 400));
    }
}
