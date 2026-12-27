//! A caller that gives up on an input operation (a timeout, a cancelled request) must not
//! leave keys down or the clipboard taken.

use std::time::Duration;

use gnome_desktop_mcp::input::{Button, TypeMethod, TypeOptions};
use tokio::time::timeout;

use crate::support::{Fixture, open, options};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_drag_still_releases_the_button() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let input = desktop.input();
    let (x, y) = fixture.center("button");

    // The caller gives up after 300 ms of a 2 s drag.
    let waiting = timeout(
        Duration::from_millis(300),
        input.drag(
            (x, y),
            fixture.center("drop-target"),
            Button::Left,
            Duration::from_secs(2),
        ),
    )
    .await;
    assert!(waiting.is_err(), "the drag was meant to be cut off");

    fixture
        .wait_event("the release of the dropped drag", "release", 0, |e| {
            e["widget"] == "button"
        })
        .await;
    // Nothing is stuck: the next click lands as a click, and a paste works.
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    fixture
        .wait_event("a click after the dropped drag", "click", 1, |e| {
            e["widget"] == "button"
        })
        .await;

    let (ex, ey) = fixture.center("entry");
    input.click(ex, ey, Button::Left, 1, &[]).await.unwrap();
    let paste = TypeOptions {
        method: TypeMethod::Paste,
        terminal: false,
    };
    input.type_text("čćž 日本", paste).await.unwrap();
    fixture.wait_text("entry", "čćž 日本").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_paste_still_puts_the_clipboard_back_and_the_next_paste_works() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let input = desktop.input();
    let (x, y) = fixture.center("entry");
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    let paste = TypeOptions {
        method: TypeMethod::Paste,
        terminal: false,
    };

    // Cut off while the paste is still going on: the caller is gone after 20 ms.
    let waiting = timeout(
        Duration::from_millis(20),
        input.type_text("first 日本", paste),
    )
    .await;
    assert!(waiting.is_err(), "the paste was meant to be cut off");

    // The paste has finished by itself; this one waits for it, then works.
    input.type_text(" second 日本", paste).await.unwrap();
    fixture.wait_text("entry", "first 日本 second 日本").await;

    // And typing with keys still works, so no key is stuck down.
    input
        .type_text(" end", TypeOptions::default())
        .await
        .unwrap();
    fixture
        .wait_text("entry", "first 日本 second 日本 end")
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_key_sequence_releases_what_it_held() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let input = desktop.input();
    let (x, y) = fixture.center("entry");
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();

    // 400 characters take about 4 s; the caller leaves after 200 ms.
    let text = "a".repeat(400);
    let waiting = timeout(
        Duration::from_millis(200),
        input.type_text(&text, TypeOptions::default()),
    )
    .await;
    assert!(waiting.is_err());

    // Once it has finished, a chord starts from a clean keyboard: ctrl+a then a typed
    // letter replaces everything, which would not happen with ctrl or shift stuck.
    input.press_key("ctrl+a").await.unwrap();
    input.type_text("z", TypeOptions::default()).await.unwrap();
    fixture.wait_text("entry", "z").await;
}
