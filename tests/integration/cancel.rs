//! A caller that gives up on an input operation (a timeout, a cancelled request) must not
//! leave keys down or the clipboard taken. An operation that has not started never starts,
//! and one that runs stops at its next step.

use std::time::{Duration, Instant};

use gnome_desktop_mcp::input::{Button, Input, TypeMethod, TypeOptions};
use tokio::time::timeout;

use crate::clipboard::copy_old;
use crate::support::{Fixture, open, options};

const PASTE: TypeOptions = TypeOptions {
    method: TypeMethod::Paste,
    terminal: false,
};

/// GDK's bit for a held Control key in the state of a key event.
const CONTROL_MASK: u64 = 1 << 2;

/// Pastes `text` and drops the call as soon as the application has the Ctrl+V key, as a
/// caller does that gives up. The fixture logs the key before it stalls.
pub(crate) async fn cancel_a_paste_at_its_key(input: &Input, fixture: &Fixture, text: &str) {
    let keys = fixture.events_of("key").len();
    tokio::select! {
        result = input.type_text(text, PASTE) => {
            panic!("the paste ended before it was cancelled: {result:?}")
        }
        _ = fixture.wait_event("the paste key arrives", "key", keys, |e| {
            e["name"] == "v" && e["state"].as_u64().is_some_and(|s| s & CONTROL_MASK != 0)
        }) => {}
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_application_gets_the_new_text_of_a_paste_that_was_cancelled_after_the_key() {
    let desktop = open(options()).await;
    // The application is busy for 1.5 s when Ctrl+V arrives, and reads the clipboard only
    // after that.
    let fixture = Fixture::launch_with(&desktop, &[("GDM_FIXTURE_PASTE_STALL_MS", "1500")]).await;
    let input = desktop.input();
    copy_old(&desktop, &fixture, "copied").await;
    // "x" replaces the selected "OLD", so that a paste of the old text is a visible change.
    input.type_text("x", TypeOptions::default()).await.unwrap();
    fixture.wait_text("entry", "x").await;
    let marker = fixture.events_of("text").len();

    cancel_a_paste_at_its_key(input, &fixture, "NEW čćž").await;
    let pasted = fixture
        .wait_event("the late paste", "text", marker, |e| e["widget"] == "entry")
        .await;
    assert_eq!(pasted["text"], "xNEW čćž");

    // The old clipboard comes back after that. This queues behind the cleanup.
    input.press_key("ctrl+a").await.unwrap();
    let texts = fixture.events_of("text");
    assert!(
        texts[marker..]
            .iter()
            .all(|e| !e["text"].as_str().unwrap_or_default().contains("OLD")),
        "the old clipboard was pasted: {texts:?}"
    );
    input.press_key("ctrl+v").await.unwrap();
    fixture.wait_text("entry", "OLD").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_long_drag_releases_the_button_long_before_it_would_end() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let input = desktop.input();
    let (x, y) = fixture.center("button");

    // The caller gives up after 300 ms of a 5 s drag.
    let started = Instant::now();
    let waiting = timeout(
        Duration::from_millis(300),
        input.drag(
            (x, y),
            fixture.center("drop-target"),
            Button::Left,
            Duration::from_secs(5),
        ),
    )
    .await;
    assert!(waiting.is_err(), "the drag was meant to be cut off");

    fixture
        .wait_event("the release of the cancelled drag", "release", 0, |e| {
            e["widget"] == "button"
        })
        .await;
    let released_after = started.elapsed();
    assert!(
        released_after < Duration::from_secs(2),
        "the button came up after {released_after:?}; the drag would have taken 5 s"
    );

    // Nothing is stuck: the next click lands as a click, and a paste works.
    let clicks = fixture.events_of("click").len();
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    fixture
        .wait_event("a click after the cancelled drag", "click", clicks, |e| {
            e["widget"] == "button"
        })
        .await;

    let (ex, ey) = fixture.center("entry");
    input.click(ex, ey, Button::Left, 1, &[]).await.unwrap();
    input.type_text("čćž 日本", PASTE).await.unwrap();
    fixture.wait_text("entry", "čćž 日本").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_click_that_is_cancelled_never_reaches_the_app() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let input = desktop.input();
    let (x, y) = fixture.center("button");
    let (ex, ey) = fixture.center("entry");

    // A 1.5 s drag holds the input. While it runs, a click queues behind it, and its
    // caller leaves after 300 ms.
    let drag = input.drag(
        (x, y),
        fixture.center("drop-target"),
        Button::Left,
        Duration::from_millis(1500),
    );
    let queued_then_cancelled = async {
        // The drag has pressed the button, so it holds the input now.
        fixture
            .wait_event("the drag presses the button", "click", 0, |e| {
                e["widget"] == "button"
            })
            .await;
        let result = timeout(
            Duration::from_millis(300),
            input.click(ex, ey, Button::Left, 1, &[]),
        )
        .await;
        assert!(result.is_err(), "the click was meant to wait for the drag");
    };
    let (dragged, ()) = tokio::join!(drag, queued_then_cancelled);
    dragged.unwrap();

    // A click that does run goes through the same queue, after the cancelled one. Had the
    // cancelled click started, its press would be in the log before this one.
    input.click(ex, ey, Button::Left, 1, &[]).await.unwrap();
    fixture
        .wait_event("the click that was not cancelled", "press", 1, |_| true)
        .await;
    let presses = fixture.events_of("press");
    assert_eq!(
        presses.len(),
        2,
        "one press for the drag and one for the last click: {presses:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelled_typing_stops_early_and_leaves_no_key_down() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let input = desktop.input();
    let (x, y) = fixture.center("entry");
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();

    // 400 characters take about 4 s; the caller leaves after 200 ms.
    let started = Instant::now();
    let text = "a".repeat(400);
    let waiting = timeout(
        Duration::from_millis(200),
        input.type_text(&text, TypeOptions::default()),
    )
    .await;
    assert!(waiting.is_err());

    // The next operation starts as soon as the typing has stopped.
    input.press_key("ctrl+a").await.unwrap();
    let stopped_after = started.elapsed();
    assert!(
        stopped_after < Duration::from_secs(2),
        "typing went on for {stopped_after:?}"
    );
    // A chord starts from a clean keyboard: ctrl+a then a typed letter replaces
    // everything, which would not happen with ctrl or shift stuck.
    input.type_text("z", TypeOptions::default()).await.unwrap();
    fixture.wait_text("entry", "z").await;

    let longest = fixture
        .events_of("text")
        .iter()
        .filter(|e| e["widget"] == "entry")
        .filter_map(|e| e["text"].as_str().map(|t| t.chars().count()))
        .max()
        .unwrap();
    assert!(longest < 200, "{longest} of 400 characters were typed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cancelled_paste_puts_the_clipboard_back_and_the_next_paste_works() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let input = desktop.input();
    let (x, y) = fixture.center("entry");
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();

    // The application puts "OLD" on the clipboard.
    input
        .type_text("OLD", TypeOptions::default())
        .await
        .unwrap();
    fixture.wait_text("entry", "OLD").await;
    input.press_key("ctrl+a").await.unwrap();
    input.press_key("ctrl+c").await.unwrap();
    fixture
        .wait_event("the application copies", "copied", 0, |e| {
            e["local"] == true
        })
        .await;

    // The caller leaves at different points of the paste: before it starts, while the
    // clipboard is taken, and while the chord is pressed. Each time the clipboard must
    // end up as it was.
    // A cancelled paste may have pressed Ctrl+V already, and then its text is still
    // pasted. So cancelled pastes go into the entry and checked pastes into the text view:
    // GTK gives a paste to the widget that had the focus at the key press.
    let (tx, ty) = fixture.center("textview");
    for (round, delay) in [0u64, 15, 40, 90].into_iter().enumerate() {
        input.click(x, y, Button::Left, 1, &[]).await.unwrap();
        let waiting = timeout(
            Duration::from_millis(delay),
            input.type_text("NEW 日本", PASTE),
        )
        .await;
        // A paste that was fast enough to finish is fine too.
        drop(waiting);

        // Put a marker in the text view first, so that pasting the old text is a visible
        // change.
        input.click(tx, ty, Button::Left, 1, &[]).await.unwrap();
        input.press_key("ctrl+a").await.unwrap();
        input.type_text("x", TypeOptions::default()).await.unwrap();
        fixture.wait_text("textview", "x").await;
        let sequence = fixture.events_of("text").len();
        input.press_key("ctrl+a").await.unwrap();
        input.press_key("ctrl+v").await.unwrap();
        fixture
            .wait_event(
                &format!("the old clipboard text after cancelled paste {round}"),
                "text",
                sequence,
                |e| e["widget"] == "textview" && e["text"] == "OLD",
            )
            .await;
    }

    // The next paste works, and typing with keys still works.
    input.press_key("ctrl+a").await.unwrap();
    input.type_text("second 日本", PASTE).await.unwrap();
    fixture.wait_text("textview", "second 日本").await;
    input
        .type_text(" end", TypeOptions::default())
        .await
        .unwrap();
    fixture.wait_text("textview", "second 日本 end").await;
}
