use gnome_desktop_mcp::desktop::DesktopOptions;
use gnome_desktop_mcp::input::Button;

use crate::support::{Fixture, open, options};

fn with(monitors: &[(u32, u32)], scale: f64) -> DesktopOptions {
    DesktopOptions {
        monitors: monitors.to_vec(),
        scale,
        ..options()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_monitors_are_laid_out_side_by_side_and_both_take_input() {
    let desktop = open(with(&[(1280, 800), (1024, 768)], 1.0)).await;
    let monitors = desktop.monitors();
    assert_eq!(monitors.len(), 2);
    assert_eq!(
        (monitors[0].monitor.x, monitors[0].monitor.width),
        (0, 1280)
    );
    assert_eq!(
        (monitors[1].monitor.x, monitors[1].monitor.width),
        (1280, 1024)
    );
    assert_eq!(monitors[1].monitor.height, 768);

    let input = desktop.input();
    for (x, y) in [
        (10.0, 10.0),
        (1279.0, 799.0),
        (1280.0, 0.0),
        (1300.0, 700.0),
        (2303.0, 767.0),
    ] {
        let at = input.move_pointer(x, y, None).await.unwrap();
        assert_eq!(at, (x as i32, y as i32));
    }
    // Inside the bounding box but below the shorter second monitor.
    let e = input.move_pointer(1300.0, 790.0, None).await.unwrap_err();
    assert_eq!(e.code(), "out_of_bounds");
    let e = input.move_pointer(2304.0, 0.0, None).await.unwrap_err();
    assert_eq!(e.code(), "out_of_bounds");
}

async fn check_scale(scale: f64, mode: (u32, u32), logical: (i32, i32)) {
    let desktop = open(with(&[mode], scale)).await;
    let monitor = &desktop.monitors()[0].monitor;
    assert_eq!(monitor.scale, scale);
    assert_eq!((monitor.width, monitor.height), logical);

    let input = desktop.input();
    let (w, h) = logical;
    for (x, y) in [(0, 0), (w - 1, h - 1), (w / 2, h / 2), (w - 1, 0), (1, 7)] {
        let at = input
            .move_pointer(f64::from(x), f64::from(y), None)
            .await
            .unwrap();
        assert_eq!(at, (x, y), "scale {scale}");
    }
    assert_eq!(
        input
            .move_pointer(f64::from(w), 0.0, None)
            .await
            .unwrap_err()
            .code(),
        "out_of_bounds"
    );

    // A click on a widget lands on it, which needs scaling in both directions to be right.
    let fixture = Fixture::launch(&desktop).await;
    let (x, y) = fixture.center("button");
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    let click = fixture
        .wait_event("a click on the button", "click", 0, |e| {
            e["widget"] == "button"
        })
        .await;
    let (bw, bh) = fixture.size("button");
    assert!(
        (click["x"].as_f64().unwrap() - bw / 2.0).abs() <= 1.5,
        "{click}"
    );
    assert!(
        (click["y"].as_f64().unwrap() - bh / 2.0).abs() <= 1.5,
        "{click}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scale_one_and_a_half() {
    // 1200x720 gives a whole logical size at 1.5; Mutter rounds other modes to another scale.
    check_scale(1.5, (1200, 720), (800, 480)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scale_two() {
    check_scale(2.0, (1280, 800), (640, 400)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_scaled_monitors_use_their_own_origins() {
    let desktop = open(with(&[(1280, 800), (1280, 800)], 2.0)).await;
    let monitors = desktop.monitors();
    assert_eq!(
        (monitors[1].monitor.x, monitors[1].monitor.width),
        (640, 640)
    );

    let input = desktop.input();
    for (x, y) in [(639, 399), (640, 0), (1279, 399), (900, 200)] {
        let at = input
            .move_pointer(f64::from(x), f64::from(y), None)
            .await
            .unwrap();
        assert_eq!(at, (x, y));
    }
}
