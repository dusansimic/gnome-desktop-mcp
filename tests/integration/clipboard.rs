use gnome_desktop_mcp::input::{TypeMethod, TypeOptions};

use crate::support::{Fixture, open, options};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_old_clipboard_text_is_back_after_a_paste() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let (x, y) = fixture.center("entry");
    let input = desktop.input();
    input.click(x, y, Default::default(), 1, &[]).await.unwrap();

    // The application puts "OLD" on the clipboard.
    input
        .type_text("OLD", TypeOptions::default())
        .await
        .unwrap();
    fixture.wait_text("entry", "OLD").await;
    input.press_key("ctrl+a").await.unwrap();
    input.press_key("ctrl+c").await.unwrap();
    // The application may take a while to claim the clipboard; do not paste before it has.
    fixture
        .wait_event("the application copies", "copied", 0, |e| {
            e["local"] == true
        })
        .await;

    let used = input
        .type_text(
            "NEW čćž",
            TypeOptions {
                method: TypeMethod::Paste,
                terminal: false,
            },
        )
        .await
        .unwrap();
    assert_eq!(used, TypeMethod::Paste);
    fixture.wait_text("entry", "NEW čćž").await;

    // Pasting again gives what was on the clipboard before, not our text.
    input.press_key("ctrl+a").await.unwrap();
    input.press_key("ctrl+v").await.unwrap();
    fixture.wait_text("entry", "OLD").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pasting_twice_with_an_empty_clipboard_works() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let (x, y) = fixture.center("entry");
    let input = desktop.input();
    input.click(x, y, Default::default(), 1, &[]).await.unwrap();

    // Not typable with the US layout, so both go through the clipboard. What the
    // clipboard holds afterwards is the subject of `an_empty_clipboard_is_empty_after_a_paste`.
    for text in ["日本", "čćž 日本"] {
        input.press_key("ctrl+a").await.unwrap();
        input.type_text(text, TypeOptions::default()).await.unwrap();
        fixture.wait_text("entry", text).await;
    }
}

fn paste() -> TypeOptions {
    TypeOptions {
        method: TypeMethod::Paste,
        terminal: false,
    }
}

/// Puts "OLD" on the clipboard and waits for `event`: "copied" means that Mutter has the
/// copy, "clipboard" only that the application says so.
pub(crate) async fn copy_old(
    desktop: &gnome_desktop_mcp::desktop::Desktop,
    fixture: &Fixture,
    event: &str,
) {
    let (x, y) = fixture.center("entry");
    let input = desktop.input();
    input.click(x, y, Default::default(), 1, &[]).await.unwrap();
    input
        .type_text("OLD", TypeOptions::default())
        .await
        .unwrap();
    fixture.wait_text("entry", "OLD").await;
    input.press_key("ctrl+a").await.unwrap();
    input.press_key("ctrl+c").await.unwrap();
    fixture
        .wait_event("the application copies", event, 0, |e| e["local"] == true)
        .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_busy_application_gets_the_pasted_text_and_not_the_old_clipboard() {
    let desktop = open(options()).await;
    // The application is busy for 600 ms when Ctrl+V arrives, much longer than the server
    // waits after the key. It reads the clipboard only after that.
    let fixture = Fixture::launch_with(&desktop, &[("GDM_FIXTURE_PASTE_STALL_MS", "600")]).await;
    copy_old(&desktop, &fixture, "copied").await;

    desktop.input().type_text("NEW čćž", paste()).await.unwrap();
    fixture.wait_text("entry", "NEW čćž").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_copy_that_reaches_mutter_after_the_paste_began_does_not_break_the_paste() {
    let desktop = open(options()).await;
    // The application says that it copied, but Mutter hears of it 40 ms later. By then the
    // paste has made its own offer, and the copy takes the clipboard away from it.
    let fixture = Fixture::launch_with(&desktop, &[("GDM_FIXTURE_COPY_STALL_MS", "40")]).await;
    copy_old(&desktop, &fixture, "clipboard").await;

    let input = desktop.input();
    input.type_text("NEW čćž", paste()).await.unwrap();
    fixture.wait_text("entry", "NEW čćž").await;
    // The late copy is what comes back.
    input.press_key("ctrl+a").await.unwrap();
    input.press_key("ctrl+v").await.unwrap();
    fixture.wait_text("entry", "OLD").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_clipboard_that_is_taken_during_a_paste_is_an_error_that_says_so() {
    let desktop = open(options()).await;
    // So late that Ctrl+V is on its way already.
    let fixture = Fixture::launch_with(&desktop, &[("GDM_FIXTURE_COPY_STALL_MS", "1000")]).await;
    copy_old(&desktop, &fixture, "clipboard").await;

    let started = std::time::Instant::now();
    let e = desktop.input().type_text("NEW", paste()).await.unwrap_err();
    assert_eq!(e.code(), "clipboard_failed", "{e}");
    assert!(e.to_string().contains("another program took"), "{e}");
    assert!(started.elapsed() < std::time::Duration::from_secs(4));

    // What the application copied is newer than what the paste saved, so it stays.
    let input = desktop.input();
    input.press_key("ctrl+a").await.unwrap();
    input.type_text("x", TypeOptions::default()).await.unwrap();
    fixture.wait_text("entry", "x").await;
    input.press_key("ctrl+a").await.unwrap();
    input.press_key("ctrl+v").await.unwrap();
    fixture.wait_text("entry", "OLD").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paste_that_no_application_takes_is_an_error() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    copy_old(&desktop, &fixture, "copied").await;

    // Focus a button: it takes no text.
    let (x, y) = fixture.center("button");
    let input = desktop.input();
    input.click(x, y, Default::default(), 1, &[]).await.unwrap();

    let e = input.type_text("NEW", paste()).await.unwrap_err();
    assert_eq!(e.code(), "clipboard_failed", "{e}");
    assert!(e.to_string().contains("no application asked"), "{e}");

    // The old text is back all the same.
    let (x, y) = fixture.center("entry");
    input.click(x, y, Default::default(), 1, &[]).await.unwrap();
    input.press_key("ctrl+a").await.unwrap();
    input.press_key("ctrl+v").await.unwrap();
    fixture.wait_text("entry", "OLD").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_clipboard_is_empty_after_a_paste() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let (x, y) = fixture.center("entry");
    let input = desktop.input();
    input.click(x, y, Default::default(), 1, &[]).await.unwrap();
    let seen = fixture.events_of("clipboard").len();

    input.type_text("a secret", paste()).await.unwrap();
    fixture.wait_text("entry", "a secret").await;
    // The application sees an empty clipboard in the end, not the text that was pasted.
    fixture
        .wait_event("the clipboard is empty again", "clipboard", seen, |e| {
            e["formats"].as_array().is_some_and(Vec::is_empty)
        })
        .await;
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    let events = fixture.events_of("clipboard");
    assert!(
        events.last().unwrap()["formats"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "{events:?}"
    );
}
