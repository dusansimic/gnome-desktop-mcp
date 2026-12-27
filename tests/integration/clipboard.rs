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
        .wait_event("the application copies", "clipboard", 0, |e| {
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

    // Not typable with the US layout, so both go through the clipboard. GTK takes the
    // clipboard over once we give it up, so what the clipboard holds afterwards is up to
    // the application and is not asserted.
    for text in ["日本", "čćž 日本"] {
        input.press_key("ctrl+a").await.unwrap();
        input.type_text(text, TypeOptions::default()).await.unwrap();
        fixture.wait_text("entry", text).await;
    }
}
