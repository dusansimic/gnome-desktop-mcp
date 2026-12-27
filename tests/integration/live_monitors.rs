//! Monitors that differ from the single plain one: offsets, negative origins, fractional
//! and mixed scales, rotation. The layout is changed with `ApplyMonitorsConfig` on the
//! private bus of a headless Shell that the test started, never on a real one.

use std::collections::HashMap;
use std::time::Duration;

use gnome_desktop_mcp::capture::screenshot::ScreenshotOptions;
use gnome_desktop_mcp::desktop::{Desktop, DesktopOptions};
use gnome_desktop_mcp::input::Button;
use zbus::{Connection, OwnedVariant, Variant};

use crate::live_support::{Harness, KillOnDrop, harness_with};
use crate::support::{Fixture, GREEN, RED, WAIT, options, shot_colour};

type Props = HashMap<String, OwnedVariant>;
type Mode = (String, i32, i32, f64, f64, Vec<f64>, Props);
type Spec = (String, String, String, String);
type Physical = (Spec, Vec<Mode>, Props);
type Logical = (i32, i32, f64, u32, bool, Vec<Spec>, Props);
type State = (u32, Vec<Physical>, Vec<Logical>, Props);
type Sent = (
    i32,
    i32,
    f64,
    u32,
    bool,
    Vec<(String, String, HashMap<String, Variant<'static>>)>,
);

/// What one monitor should look like after the change.
struct Plan {
    connector: &'static str,
    at: (i32, i32),
    scale: f64,
    /// `MtkMonitorTransform`: 0 normal, 1 turned by 90 degrees.
    transform: u32,
    primary: bool,
}

async fn state(conn: &Connection) -> State {
    conn.call_method(
        Some("org.gnome.Mutter.DisplayConfig"),
        "/org/gnome/Mutter/DisplayConfig",
        Some("org.gnome.Mutter.DisplayConfig"),
        "GetCurrentState",
        &(),
    )
    .await
    .unwrap()
    .body()
    .deserialize()
    .unwrap()
}

/// Applies a layout, temporarily (nothing is stored), in the given layout mode: 1 is
/// logical, 2 is physical.
async fn apply(conn: &Connection, layout_mode: u32, plans: &[Plan]) {
    let (serial, physical, ..) = state(conn).await;
    let logical: Vec<Sent> = plans
        .iter()
        .map(|p| {
            let (spec, modes, _) = physical
                .iter()
                .find(|(spec, ..)| spec.0 == p.connector)
                .unwrap_or_else(|| panic!("no monitor {}", p.connector));
            let current = modes
                .iter()
                .find(|m| {
                    m.6.get("is-current")
                        .and_then(|v| bool::try_from(v).ok())
                        .unwrap_or(false)
                })
                .unwrap();
            assert!(
                current.5.iter().any(|s| (s - p.scale).abs() < 0.01),
                "{} does not support scale {}; it supports {:?}",
                p.connector,
                p.scale,
                current.5
            );
            // Mutter wants the exact value it listed.
            let scale = *current
                .5
                .iter()
                .find(|s| (*s - p.scale).abs() < 0.01)
                .unwrap();
            (
                p.at.0,
                p.at.1,
                scale,
                p.transform,
                p.primary,
                vec![(spec.0.clone(), current.0.clone(), HashMap::new())],
            )
        })
        .collect();
    let mut props: HashMap<&str, Variant> = HashMap::new();
    props.insert("layout-mode", Variant::from(layout_mode));
    conn.call_method(
        Some("org.gnome.Mutter.DisplayConfig"),
        "/org/gnome/Mutter/DisplayConfig",
        Some("org.gnome.Mutter.DisplayConfig"),
        "ApplyMonitorsConfig",
        &(serial, 1u32, logical, props),
    )
    .await
    .unwrap_or_else(|e| panic!("ApplyMonitorsConfig: {e}"));
}

fn two_monitors() -> DesktopOptions {
    DesktopOptions {
        monitors: vec![(1920, 1080), (1280, 800)],
        ..options()
    }
}

async fn wait_for_changed(desktop: &Desktop) {
    let deadline = std::time::Instant::now() + WAIT;
    while desktop.input().move_pointer(5.0, 5.0, None).await.is_ok() {
        assert!(
            std::time::Instant::now() < deadline,
            "the desktop never noticed the change"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// The size Mutter gives a logical monitor: the mode over the scale, rounded.
fn logical_size(mode: (i32, i32), scale: f64, rotated: bool) -> (i32, i32) {
    let (w, h) = if rotated { (mode.1, mode.0) } else { mode };
    (
        (f64::from(w) / scale).round() as i32,
        (f64::from(h) / scale).round() as i32,
    )
}

/// Moves to the middle of every monitor, to its corners, and just outside it, and checks
/// where the pointer really is.
async fn check_pointer(live: &Desktop) {
    let input = live.input();
    for stream in live.monitors() {
        let m = &stream.monitor;
        let (w, h) = (m.width, m.height);
        for (x, y) in [
            (m.x, m.y),
            (m.x + w - 1, m.y + h - 1),
            (m.x + w / 2, m.y + h / 2),
            (m.x + w - 1, m.y),
            (m.x + 3, m.y + h - 4),
        ] {
            let at = input
                .move_pointer(f64::from(x), f64::from(y), None)
                .await
                .unwrap_or_else(|e| panic!("{} ({x}, {y}): {e}", m.connector));
            assert_eq!(at, (x, y), "{} scale {}", m.connector, m.scale);
        }
    }
}

/// How many clicks, each with a screenshot right after it, `check_fixture_on` makes.
const ROUNDS: usize = 8;

/// A fixture on monitor `index`: the window opens where the pointer is. A click on its
/// button lands in the middle of the button, and a screenshot of the monitor shows the
/// result at the place that `shot_point` says.
async fn check_fixture_on(live: &Desktop, index: usize) {
    let monitor = live.monitors()[index].monitor.clone();
    let input = live.input();
    input
        .move_pointer(
            f64::from(monitor.x + monitor.width / 2),
            f64::from(monitor.y + monitor.height / 2),
            None,
        )
        .await
        .unwrap();
    let fixture = Fixture::launch(live).await;
    let _kill = KillOnDrop(fixture.pid);
    let frame = fixture.window.frame;
    assert!(
        monitor.contains(f64::from(frame[0] + 5), f64::from(frame[1] + 5)),
        "the window {frame:?} is not on {} ({}, {}, {}x{})",
        monitor.connector,
        monitor.x,
        monitor.y,
        monitor.width,
        monitor.height
    );

    let (x, y) = fixture.center("button");
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    let click = fixture
        .wait_event("a click on the button", "click", 0, |e| {
            e["widget"] == "button"
        })
        .await;
    let (bw, bh) = fixture.size("button");
    for (value, half) in [(&click["x"], bw), (&click["y"], bh)] {
        assert!(
            (value.as_f64().unwrap() - half / 2.0).abs() <= 1.5,
            "{} scale {}: {click}",
            monitor.connector,
            monitor.scale
        );
    }

    // One screenshot with the default settling, right after the click: it must show the
    // result of the click. The full size keeps the small indicator sharp on a big monitor.
    let shot = live
        .screenshot(ScreenshotOptions {
            monitor: Some(index),
            full: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(shot.monitor, index);
    assert_eq!(
        (
            shot.region.x,
            shot.region.y,
            shot.region.width,
            shot.region.height
        ),
        (monitor.x, monitor.y, monitor.width, monitor.height)
    );
    assert_eq!(
        shot_colour(&shot, fixture.rect("indicator")),
        Some(GREEN),
        "{} ({}, {}) scale {}: indicator {:?}, window {frame:?}, region {:?}, settled {:?}",
        monitor.connector,
        monitor.x,
        monitor.y,
        monitor.scale,
        fixture.rect("indicator"),
        shot.region,
        shot.settled
    );
    // A pixel of the screenshot converts back to the logical position it came from, and a
    // click on it, by shot_id, hits the button.
    let rect = fixture.rect("button");
    let (cx, cy) = (rect.x + rect.width / 2, rect.y + rect.height / 2);
    let px = f64::from(cx - monitor.x) * shot.scale;
    let py = f64::from(cy - monitor.y) * shot.scale;
    let (lx, ly) = live.shot_point(shot.shot_id, px, py).unwrap();
    assert!((lx - f64::from(cx)).abs() <= 1.0, "{lx} vs {cx}");
    assert!((ly - f64::from(cy)).abs() <= 1.0, "{ly} vs {cy}");
    let (hx, hy) = live.point(px, py, Some(shot.shot_id)).unwrap();
    input.click(hx, hy, Button::Left, 1, &[]).await.unwrap();
    fixture
        .wait_event("a click through the screenshot", "click", 1, |e| {
            e["widget"] == "button"
        })
        .await;
    // More rounds, each with one default screenshot right after a click. The indicator
    // flips with every click, so a screenshot that shows the state from before the click
    // is wrong. (Two clicks have happened so far.) Mutter records a frame of a monitor at
    // most every 33 ms, and for a monitor that is not at the origin of the layout it did
    // not record the follow-up frame, so such a screenshot was stale about one time in
    // three. See `Capture::refresh`.
    for round in 3..=ROUNDS {
        input.click(hx, hy, Button::Left, 1, &[]).await.unwrap();
        let shot = live
            .screenshot(ScreenshotOptions {
                monitor: Some(index),
                full: true,
                ..Default::default()
            })
            .await
            .unwrap();
        let want = if round % 2 == 1 { GREEN } else { RED };
        assert_eq!(
            shot_colour(&shot, fixture.rect("indicator")),
            Some(want),
            "{} ({}, {}) scale {}: after click {round}: settled {:?}",
            monitor.connector,
            monitor.x,
            monitor.y,
            monitor.scale,
            shot.settled
        );
    }
    let clicked = fixture.events_of("clicked");
    assert_eq!(
        clicked.last().and_then(|e| e["count"].as_u64()),
        Some(ROUNDS as u64),
        "every click was handled once"
    );
    drop(_kill);
    // The window must be gone before the next fixture looks for its title.
    let deadline = std::time::Instant::now() + WAIT;
    while !live.windows().await.unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the fixture window did not go away"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn scenario(h: &Harness, layout_mode: u32, plans: &[Plan]) {
    let conn = h.bus().await;
    let before = h.open_live().await;
    apply(&conn, layout_mode, plans).await;

    // A desktop that was opened before the change refuses to aim with the old layout.
    wait_for_changed(&before).await;
    let e = before
        .input()
        .move_pointer(5.0, 5.0, None)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "monitors_changed", "{e}");
    let e = before
        .screenshot(ScreenshotOptions::default())
        .await
        .unwrap_err();
    assert_eq!(e.code(), "monitors_changed", "{e}");
    let e = before
        .input()
        .click(5.0, 5.0, Button::Left, 1, &[])
        .await
        .unwrap_err();
    assert_eq!(e.code(), "monitors_changed", "{e}");
    let e = before
        .record_start(Default::default())
        .await
        .expect_err("recording refuses");
    assert_eq!(e.code(), "monitors_changed", "{e}");
    let status = before.status().await.unwrap();
    assert!(
        status
            .monitors_changed
            .as_deref()
            .unwrap_or_default()
            .contains("Meta-"),
        "{:?}",
        status.monitors_changed
    );
    before.close().await;

    // Opened again, it works on the new layout.
    let live = h.open_live().await;
    let (_, physical, ..) = state(&conn).await;
    for plan in plans {
        let stream = live
            .monitors()
            .iter()
            .find(|s| s.monitor.connector == plan.connector)
            .unwrap_or_else(|| panic!("no stream for {}", plan.connector));
        let m = &stream.monitor;
        let mode = physical
            .iter()
            .find(|(spec, ..)| spec.0 == plan.connector)
            .and_then(|(_, modes, _)| {
                modes.iter().find(|m| {
                    m.6.get("is-current")
                        .and_then(|v| bool::try_from(v).ok())
                        .unwrap_or(false)
                })
            })
            .unwrap();
        assert_eq!((m.x, m.y), plan.at, "{}", plan.connector);
        assert_eq!(m.primary, plan.primary);
        let expected = if layout_mode == 2 {
            if plan.transform % 2 == 1 {
                (mode.2, mode.1)
            } else {
                (mode.1, mode.2)
            }
        } else {
            logical_size((mode.1, mode.2), plan.scale, plan.transform % 2 == 1)
        };
        // Mutter's own rounding may differ from ours by one pixel; the rectangle that it
        // reports for the stream is what the desktop uses.
        assert!(
            (m.width - expected.0).abs() <= 1 && (m.height - expected.1).abs() <= 1,
            "{}: {}x{} instead of {expected:?}",
            plan.connector,
            m.width,
            m.height
        );
    }
    check_pointer(&live).await;
    for index in 0..live.monitors().len() {
        // A rotated monitor is too narrow for the window of the fixture; only the pointer
        // is checked there.
        if plans
            .iter()
            .find(|p| p.connector == live.monitors()[index].monitor.connector)
            .is_some_and(|p| p.transform % 2 == 1)
        {
            continue;
        }
        check_fixture_on(&live, index).await;
    }
    live.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_primary_monitor_does_not_have_to_be_at_the_origin() {
    let h = harness_with(two_monitors(), false).await;
    // Mutter keeps the top left of the layout at (0, 0) and refuses negative positions, so
    // a monitor left of the primary pushes the primary to the right. Meta-1 (1280x800 at
    // 125%) is 1024x640 and sits left of the primary, 50 pixels down.
    scenario(
        &h,
        1,
        &[
            Plan {
                connector: "Meta-0",
                at: (1024, 0),
                scale: 1.5,
                transform: 0,
                primary: true,
            },
            Plan {
                connector: "Meta-1",
                at: (0, 50),
                scale: 1.25,
                transform: 0,
                primary: false,
            },
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_scales_with_the_second_monitor_above_the_first() {
    let h = harness_with(two_monitors(), false).await;
    // Meta-0 at 167% is 1152x648; Meta-1 at 100% sits above it, left-aligned.
    scenario(
        &h,
        1,
        &[
            Plan {
                connector: "Meta-0",
                at: (0, 800),
                scale: 1.6667,
                transform: 0,
                primary: true,
            },
            Plan {
                connector: "Meta-1",
                at: (0, 0),
                scale: 1.0,
                transform: 0,
                primary: false,
            },
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_physical_layout_mode_keeps_pixel_sizes() {
    let h = harness_with(two_monitors(), false).await;
    let conn = h.bus().await;
    let (.., props) = state(&conn).await;
    let supported = props
        .get("supports-changing-layout-mode")
        .and_then(|v| bool::try_from(v).ok())
        .unwrap_or(false);
    assert!(supported, "this Shell cannot change the layout mode");
    // In the physical mode a scale does not shrink the logical size.
    scenario(
        &h,
        2,
        &[
            Plan {
                connector: "Meta-0",
                at: (0, 0),
                scale: 2.0,
                transform: 0,
                primary: true,
            },
            Plan {
                connector: "Meta-1",
                at: (1920, 0),
                scale: 1.0,
                transform: 0,
                primary: false,
            },
        ],
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rotated_monitor_has_swapped_sides_and_takes_input() {
    let h = harness_with(two_monitors(), false).await;
    // Meta-1 turned by 90 degrees is 800x1280 logical, to the right of the primary.
    scenario(
        &h,
        1,
        &[
            Plan {
                connector: "Meta-0",
                at: (0, 0),
                scale: 1.0,
                transform: 0,
                primary: true,
            },
            Plan {
                connector: "Meta-1",
                at: (1920, 0),
                scale: 1.0,
                transform: 1,
                primary: false,
            },
        ],
    )
    .await;
}
