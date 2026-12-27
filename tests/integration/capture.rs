//! Screenshots. The pixels are the subject here, so these tests look at them; every other
//! test asserts on the events and text of the fixture instead.

use std::time::{Duration, Instant};

use gnome_desktop_mcp::capture::Rect;
use gnome_desktop_mcp::capture::screenshot::{SETTLE_LIMIT, ScreenshotOptions};
use gnome_desktop_mcp::desktop::{Condition, DesktopOptions};
use gnome_desktop_mcp::input::Button;

use crate::support::{Fixture, GREEN, RED, Stopped, decode, open, options, shot_colour};

fn with(monitors: &[(u32, u32)], scale: f64) -> DesktopOptions {
    DesktopOptions {
        monitors: monitors.to_vec(),
        scale,
        ..options()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screenshot_right_after_a_click_shows_its_result_50_of_50() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let (x, y) = fixture.center("button");
    let indicator = fixture.rect("indicator");
    let mut slowest = Duration::ZERO;

    for round in 1..=50 {
        desktop
            .input()
            .click(x, y, Button::Left, 1, &[])
            .await
            .unwrap();
        let started = Instant::now();
        let shot = desktop.screenshot(Default::default()).await.unwrap();
        slowest = slowest.max(started.elapsed());

        let expected = if round % 2 == 1 { GREEN } else { RED };
        assert_eq!(
            shot_colour(&shot, indicator),
            Some(expected),
            "round {round}, settled: {:?}",
            shot.settled
        );
        assert_eq!(shot.settled, Some(true), "round {round} never settled");
    }
    let clicks = fixture
        .events_of("click")
        .iter()
        .filter(|e| e["widget"] == "button")
        .count();
    assert_eq!(clicks, 50);
    eprintln!("slowest screenshot after a click: {slowest:?}");
}

/// An app that is slow to answer a click, for more than the quiet time of a screenshot.
/// No frame arrives while it is blocked, but the screenshot must not count that as a screen
/// that stopped changing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screenshot_waits_for_an_app_that_is_slow_to_show_the_result_of_a_click() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch_with(&desktop, &[("GDM_FIXTURE_STALL_MS", "400")]).await;
    let (x, y) = fixture.center("button");
    let indicator = fixture.rect("indicator");

    for round in 1..=4 {
        desktop
            .input()
            .click(x, y, Button::Left, 1, &[])
            .await
            .unwrap();
        let shot = desktop.screenshot(Default::default()).await.unwrap();
        let expected = if round % 2 == 1 { GREEN } else { RED };
        assert_eq!(
            shot_colour(&shot, indicator),
            Some(expected),
            "round {round}, settled: {:?}",
            shot.settled
        );
        assert_eq!(shot.settled, Some(true), "round {round} never settled");
    }
}

/// An app that does not run at all cannot show anything. The screenshot says that the
/// screen did not settle, after no more than the settle limit, and it is not an error.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screenshot_of_a_desktop_with_a_stopped_app_says_it_did_not_settle() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;

    let stopped = Stopped::new(fixture.pid);
    let started = Instant::now();
    let shot = desktop.screenshot(Default::default()).await.unwrap();
    let took = started.elapsed();
    assert_eq!(shot.settled, Some(false));
    assert!(
        took <= SETTLE_LIMIT + Duration::from_millis(500),
        "took {took:?}, the limit is {SETTLE_LIMIT:?}"
    );
    // Without settling nothing is checked and nothing waits.
    let started = Instant::now();
    let quick = desktop
        .screenshot(ScreenshotOptions {
            settle: false,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(quick.settled, None);
    assert!(started.elapsed() < Duration::from_millis(500));

    // The app runs again, and the screen settles.
    drop(stopped);
    let (x, y) = fixture.center("button");
    desktop
        .input()
        .click(x, y, Button::Left, 1, &[])
        .await
        .unwrap();
    let shot = desktop.screenshot(Default::default()).await.unwrap();
    assert_eq!(shot.settled, Some(true));
    assert_eq!(shot_colour(&shot, fixture.rect("indicator")), Some(GREEN));
}

/// The same goes for waiting until the screen is still: an app that does not run is not
/// a screen that is still.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_for_a_still_screen_does_not_match_while_an_app_is_stopped() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let still = Condition::Still {
        monitor: None,
        quiet: Duration::from_millis(200),
    };

    let stopped = Stopped::new(fixture.pid);
    let started = Instant::now();
    let waited = desktop
        .wait_for(&still, Duration::from_millis(1500))
        .await
        .unwrap();
    assert!(!waited.matched);
    assert!(started.elapsed() < Duration::from_millis(2500));

    drop(stopped);
    let waited = desktop
        .wait_for(&still, Duration::from_secs(10))
        .await
        .unwrap();
    assert!(waited.matched);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_idle_desktop_gives_identical_settled_screenshots() {
    let desktop = open(options()).await;

    let first = desktop.screenshot(Default::default()).await.unwrap();
    let second = desktop.screenshot(Default::default()).await.unwrap();

    for shot in [&first, &second] {
        assert_eq!(shot.settled, Some(true));
        assert_eq!((shot.width, shot.height), (1280, 800));
        assert_eq!(shot.region, Rect::new(0, 0, 1280, 800));
        assert_eq!(shot.scale, 1.0);
        assert_eq!(shot.monitor, 0);
    }
    assert_eq!((first.shot_id, second.shot_id), (1, 2));
    assert_eq!(decode(&first.png), decode(&second.png));

    // Image pixels convert to logical ones, and unknown shots are an error.
    assert_eq!(desktop.shot_point(2, 100.0, 50.0).unwrap(), (100.0, 50.0));
    assert_eq!(
        desktop.shot_point(77, 1.0, 1.0).unwrap_err().code(),
        "unknown_shot"
    );
    assert_eq!(
        desktop.shot_point(1, 1280.0, 1.0).unwrap_err().code(),
        "invalid_argument"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_screenshot_waits_for_a_quiet_screen_and_is_quick_when_nothing_moves() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;

    let started = Instant::now();
    let idle = desktop.screenshot(Default::default()).await.unwrap();
    let idle_time = started.elapsed();
    assert_eq!(idle.settled, Some(true));
    assert!(idle_time >= Duration::from_millis(100), "{idle_time:?}");

    let (x, y) = fixture.center("button");
    desktop
        .input()
        .click(x, y, Button::Left, 1, &[])
        .await
        .unwrap();
    let started = Instant::now();
    let after_click = desktop.screenshot(Default::default()).await.unwrap();
    let click_time = started.elapsed();
    eprintln!("screenshot latency at 1280x800: idle {idle_time:?}, after a click {click_time:?}");
    assert_eq!(after_click.settled, Some(true));

    let started = Instant::now();
    let now = desktop
        .screenshot(ScreenshotOptions {
            settle: false,
            ..Default::default()
        })
        .await
        .unwrap();
    eprintln!("without settling: {:?}", started.elapsed());
    assert_eq!(now.settled, None, "nothing was checked");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn constant_animation_is_reported_as_not_settled() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let (x, y) = fixture.center("animate-toggle");
    let input = desktop.input();

    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    fixture
        .wait_event("the animation starts", "animation", 0, |e| {
            e["active"] == true
        })
        .await;
    let started = Instant::now();
    let moving = desktop.screenshot(Default::default()).await.unwrap();
    assert_eq!(moving.settled, Some(false));
    let took = started.elapsed();
    assert!(
        took >= Duration::from_millis(950) && took < Duration::from_millis(1500),
        "{took:?}"
    );

    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    fixture
        .wait_event("the animation stops", "animation", 1, |e| {
            e["active"] == false
        })
        .await;
    assert_eq!(
        desktop
            .screenshot(Default::default())
            .await
            .unwrap()
            .settled,
        Some(true)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn window_and_region_crops_show_the_same_pixels_as_the_full_screen() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let full = desktop.screenshot(Default::default()).await.unwrap();
    let full_image = decode(&full.png);

    let frame = Rect::from(fixture.window.frame);
    let window = desktop
        .screenshot(ScreenshotOptions {
            window: Some(fixture.window.id),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(window.region, frame);
    assert_eq!(
        (window.width, window.height),
        (frame.width as u32, frame.height as u32)
    );
    let window_image = decode(&window.png);
    for (x, y) in [
        (0, 0),
        (30, 40),
        (frame.width as u32 - 1, frame.height as u32 - 1),
    ] {
        assert_eq!(
            window_image.get_pixel(x, y),
            full_image.get_pixel(frame.x as u32 + x, frame.y as u32 + y)
        );
    }
    assert_eq!(shot_colour(&window, fixture.rect("indicator")), Some(RED));

    let indicator = fixture.rect("indicator");
    let region = desktop
        .screenshot(ScreenshotOptions {
            region: Some(indicator),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(region.region, indicator);
    assert_eq!(
        (region.width, region.height),
        (indicator.width as u32, indicator.height as u32)
    );
    let region_image = decode(&region.png);
    assert!(region_image.pixels().all(|p| p.0 == RED));
    // A pixel of the crop is the pixel of the desktop it was converted from.
    let (lx, ly) = desktop.shot_point(region.shot_id, 5.0, 7.0).unwrap();
    assert_eq!(
        (lx, ly),
        (f64::from(indicator.x + 5), f64::from(indicator.y + 7))
    );

    for (what, options) in [
        (
            "a region over the edge",
            ScreenshotOptions {
                region: Some(Rect::new(1200, 700, 200, 200)),
                ..Default::default()
            },
        ),
        (
            "a region outside",
            ScreenshotOptions {
                region: Some(Rect::new(-10, 0, 20, 20)),
                ..Default::default()
            },
        ),
    ] {
        let e = desktop.screenshot(options).await.unwrap_err();
        assert_eq!(e.code(), "out_of_bounds", "{what}");
    }
    let e = desktop
        .screenshot(ScreenshotOptions {
            window: Some(u64::MAX),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(e.code(), "window_not_found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_second_monitor_has_its_own_picture_and_coordinates() {
    let desktop = open(with(&[(1280, 800), (1024, 768)], 1.0)).await;
    let fixture = Fixture::launch(&desktop).await;

    let first = desktop.screenshot(Default::default()).await.unwrap();
    assert_eq!((first.monitor, first.width, first.height), (0, 1280, 800));
    assert_eq!(shot_colour(&first, fixture.rect("indicator")), Some(RED));

    let second = desktop
        .screenshot(ScreenshotOptions {
            monitor: Some(1),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!(
        (second.monitor, second.width, second.height),
        (1, 1024, 768)
    );
    assert_eq!(second.region, Rect::new(1280, 0, 1024, 768));
    assert!(
        decode(&second.png).pixels().all(|p| p.0 != RED),
        "the window is not on the second monitor"
    );
    assert_eq!(
        desktop.shot_point(second.shot_id, 10.0, 20.0).unwrap(),
        (1290.0, 20.0)
    );

    let part = desktop
        .screenshot(ScreenshotOptions {
            region: Some(Rect::new(1300, 10, 100, 50)),
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!((part.monitor, part.width, part.height), (1, 100, 50));
    assert_eq!(
        desktop.shot_point(part.shot_id, 0.0, 0.0).unwrap(),
        (1300.0, 10.0)
    );

    let spanning = desktop
        .screenshot(ScreenshotOptions {
            region: Some(Rect::new(1200, 0, 200, 100)),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(spanning.code(), "out_of_bounds");
    let missing = desktop
        .screenshot(ScreenshotOptions {
            monitor: Some(2),
            ..Default::default()
        })
        .await
        .unwrap_err();
    assert_eq!(missing.code(), "invalid_argument");
}

async fn check_scaled(scale: f64, mode: (u32, u32), logical: (i32, i32)) {
    let desktop = open(with(&[mode], scale)).await;
    let fixture = Fixture::launch(&desktop).await;
    let shot = desktop.screenshot(Default::default()).await.unwrap();
    assert_eq!((shot.width, shot.height), mode, "scale {scale}");
    assert_eq!(shot.scale, scale);
    assert_eq!(shot.region, Rect::new(0, 0, logical.0, logical.1));
    let indicator = fixture.rect("indicator");
    assert_eq!(shot_colour(&shot, indicator), Some(RED), "scale {scale}");

    // A pixel in the middle of the button converts back to where the click has to go.
    let (cx, cy) = fixture.center("button");
    let (px, py) = ((cx * scale).round(), (cy * scale).round());
    let (lx, ly) = desktop.shot_point(shot.shot_id, px, py).unwrap();
    assert!((lx - cx).abs() <= 0.5 / scale + 1e-9, "{lx} vs {cx}");
    assert!((ly - cy).abs() <= 0.5 / scale + 1e-9, "{ly} vs {cy}");
    desktop
        .input()
        .click(lx, ly, Button::Left, 1, &[])
        .await
        .unwrap();
    fixture
        .wait_event("a click on the button", "click", 0, |e| {
            e["widget"] == "button"
        })
        .await;

    // A crop is aligned to the pixels of the monitor, which at 150% are not whole logical
    // pixels, so its size is in stream pixels. The edges of a widget blend into the
    // background there, so crop a little inside it.
    let inside = Rect::new(
        indicator.x + 3,
        indicator.y + 3,
        indicator.width - 6,
        indicator.height - 6,
    );
    let part = desktop
        .screenshot(ScreenshotOptions {
            region: Some(inside),
            ..Default::default()
        })
        .await
        .unwrap();
    let expected = |len: i32| (f64::from(len) * scale).round() as i64;
    assert!((i64::from(part.width) - expected(inside.width)).abs() <= 1);
    assert!((i64::from(part.height) - expected(inside.height)).abs() <= 1);
    assert!(decode(&part.png).pixels().all(|p| p.0 == GREEN));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screenshots_at_scale_one_and_a_half() {
    check_scaled(1.5, (1200, 720), (800, 480)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn screenshots_at_scale_two() {
    check_scaled(2.0, (1280, 800), (640, 400)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn big_screens_are_scaled_down_unless_full_is_asked_for() {
    let desktop = open(with(&[(2560, 1600)], 1.0)).await;

    let small = desktop.screenshot(Default::default()).await.unwrap();
    assert_eq!((small.width, small.height), (1568, 980));
    assert!((small.scale - 0.6125).abs() < 1e-9, "{}", small.scale);
    assert_eq!(small.region, Rect::new(0, 0, 2560, 1600));
    assert_eq!(decode(&small.png).dimensions(), (1568, 980));
    let (x, y) = desktop.shot_point(small.shot_id, 784.0, 490.0).unwrap();
    assert!(
        (x - 1280.0).abs() < 1.0 && (y - 800.0).abs() < 1.0,
        "{x} {y}"
    );

    let full = desktop
        .screenshot(ScreenshotOptions {
            full: true,
            ..Default::default()
        })
        .await
        .unwrap();
    assert_eq!((full.width, full.height, full.scale), (2560, 1600, 1.0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn capture_stops_with_an_error_when_the_shell_dies() {
    let desktop = open(options()).await;
    desktop.screenshot(Default::default()).await.unwrap();

    let pid = rustix::process::Pid::from_raw(desktop.shell_pid().unwrap() as i32).unwrap();
    rustix::process::kill_process(pid, rustix::process::Signal::KILL).unwrap();
    desktop.wait_closed().await;

    let outcome = tokio::time::timeout(
        Duration::from_secs(10),
        desktop.screenshot(Default::default()),
    )
    .await
    .expect("a screenshot of a dead desktop must not hang");
    assert_eq!(outcome.unwrap_err().code(), "desktop_closed");
    desktop.close().await.assert_clean();
}
