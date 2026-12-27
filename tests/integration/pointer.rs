use std::time::Duration;

use gnome_desktop_mcp::input::{Button, Scroll};
use serde_json::Value;

use crate::support::{Fixture, open, options};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_move_lands_exactly_on_the_target() {
    let desktop = open(options()).await;

    let at = desktop
        .input()
        .move_pointer(640.0, 400.0, None)
        .await
        .unwrap();

    assert_eq!(at, (640, 400));
    assert_eq!(desktop.shell().pointer().await.unwrap(), (640, 400));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn moves_reach_corners_and_reject_points_outside() {
    let desktop = open(options()).await;
    let input = desktop.input();

    for (x, y) in [(0.0, 0.0), (1279.0, 799.0), (0.0, 799.0), (100.5, 200.9)] {
        let at = input.move_pointer(x, y, None).await.unwrap();
        assert_eq!(at, (x.floor() as i32, y.floor() as i32));
    }
    for (x, y) in [(1280.0, 0.0), (0.0, 800.0), (-1.0, 5.0)] {
        let e = input.move_pointer(x, y, None).await.unwrap_err();
        assert_eq!(e.code(), "out_of_bounds", "({x}, {y})");
    }
    assert_eq!(
        desktop.shell().pointer().await.unwrap(),
        (100, 200),
        "pointer stays put"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timed_move_takes_about_that_long_and_ends_exactly() {
    let desktop = open(options()).await;
    desktop
        .input()
        .move_pointer(10.0, 10.0, None)
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let at = desktop
        .input()
        .move_pointer(900.0, 600.0, Some(Duration::from_millis(400)))
        .await
        .unwrap();

    assert_eq!(at, (900, 600));
    assert!(
        started.elapsed() >= Duration::from_millis(350),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn click_double_click_and_right_click_arrive_in_the_fixture() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let (x, y) = fixture.center("button");
    let (w, h) = fixture.size("button");
    let input = desktop.input();

    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    let click = fixture
        .wait_event("a left click on the button", "click", 0, |e| {
            e["widget"] == "button" && e["button"] == 1 && e["count"] == 1
        })
        .await;
    // The click must land where we aimed, which checks the window origin used by the tests.
    assert!(
        (click["x"].as_f64().unwrap() - w / 2.0).abs() <= 1.5,
        "{click}"
    );
    assert!(
        (click["y"].as_f64().unwrap() - h / 2.0).abs() <= 1.5,
        "{click}"
    );
    fixture
        .wait_event("the release", "release", 0, |e| {
            e["widget"] == "button" && e["button"] == 1
        })
        .await;

    input.click(x, y, Button::Left, 2, &[]).await.unwrap();
    fixture
        .wait_event("a double click", "click", 1, |e| {
            e["button"] == 1 && e["count"] == 2
        })
        .await;

    input.click(x, y, Button::Right, 1, &[]).await.unwrap();
    fixture
        .wait_event("a right click", "click", 0, |e| e["button"] == 3)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn drag_from_the_source_to_the_target_drops() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;

    desktop
        .input()
        .drag(
            fixture.center("drag-source"),
            fixture.center("drop-target"),
            Button::Left,
            Duration::from_millis(400),
        )
        .await
        .unwrap();

    fixture
        .wait_event("a drop", "drop", 0, |e| e["value"] == "fixture-payload")
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scroll_steps_and_pixels_arrive() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let at = fixture.center("scroll-area");

    desktop
        .input()
        .scroll(Some(at), Scroll::Steps { dx: 0, dy: 3 })
        .await
        .unwrap();
    let steps = fixture
        .wait_event("wheel scrolling down", "scroll", 0, |e| {
            e["dy"].as_f64().unwrap_or(0.0) > 0.0
        })
        .await;
    assert_eq!(steps["dx"].as_f64().unwrap(), 0.0);

    desktop
        .input()
        .scroll(None, Scroll::Steps { dx: -2, dy: 0 })
        .await
        .unwrap();
    fixture
        .wait_event("wheel scrolling left", "scroll", 0, |e| {
            e["dx"].as_f64().unwrap_or(0.0) < 0.0
        })
        .await;

    let seen = fixture.events_of("scroll").len();
    desktop
        .input()
        .scroll(None, Scroll::Pixels { dx: 0.0, dy: 25.0 })
        .await
        .unwrap();
    fixture
        .wait_event("smooth scrolling", "scroll", seen, |e| {
            e["dy"].as_f64().unwrap_or(0.0) > 0.0
        })
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_drag_releases_the_button() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let (x, y) = fixture.center("button");

    let e = desktop
        .input()
        .drag(
            (x, y),
            (5000.0, 5000.0),
            Button::Left,
            Duration::from_millis(100),
        )
        .await
        .unwrap_err();

    assert_eq!(e.code(), "out_of_bounds");
    fixture
        .wait_event("the release of the failed drag", "release", 0, |e| {
            e["widget"] == "button"
        })
        .await;
    // And a normal click afterwards still works, so no button is stuck.
    let seen = fixture.events_of("click").len();
    desktop
        .input()
        .click(x, y, Button::Left, 1, &[])
        .await
        .unwrap();
    // The failed drag pressed the button too, so this one may count as a double click.
    let pressed = |e: &Value| e["widget"] == "button";
    fixture
        .wait_event("a click after the error", "click", seen, pressed)
        .await;
}
