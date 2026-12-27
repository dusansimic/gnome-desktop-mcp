use gnome_desktop_mcp::input::{TypeMethod, TypeOptions};

use crate::support::{Fixture, open, options, options_with_layouts};

const MIXED: &str = "Hello čćž 日本 🙂";

/// 184 characters of ASCII.
fn long_ascii() -> String {
    "The quick brown fox jumps over 123 lazy dogs! ".repeat(4)[..184].to_owned()
}

async fn focus_entry(desktop: &gnome_desktop_mcp::desktop::Desktop, fixture: &Fixture) {
    let (x, y) = fixture.center("entry");
    desktop
        .input()
        .click(x, y, Default::default(), 1, &[])
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mixed_script_text_arrives_complete_including_the_first_letter() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    focus_entry(&desktop, &fixture).await;

    let used = desktop
        .input()
        .type_text(MIXED, TypeOptions::default())
        .await
        .unwrap();

    assert_eq!(used, TypeMethod::Paste, "the US layout has no č");
    fixture.wait_text("entry", MIXED).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn long_ascii_text_typed_as_keys_arrives_complete() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    focus_entry(&desktop, &fixture).await;
    let text = long_ascii();
    assert_eq!(text.chars().count(), 184);

    let used = desktop
        .input()
        .type_text(&text, TypeOptions::default())
        .await
        .unwrap();

    assert_eq!(used, TypeMethod::Keys);
    fixture.wait_text("entry", &text).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn explicit_keys_for_missing_characters_is_an_error_and_types_nothing() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    focus_entry(&desktop, &fixture).await;

    let e = desktop
        .input()
        .type_text(
            "abč",
            TypeOptions {
                method: TypeMethod::Keys,
                terminal: false,
            },
        )
        .await
        .unwrap_err();

    assert_eq!(e.code(), "key_unavailable");
    desktop.input().press_key("x").await.unwrap();
    fixture.wait_text("entry", "x").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn key_chords_reach_the_application_with_modifiers() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    focus_entry(&desktop, &fixture).await;

    desktop.input().press_key("ctrl+shift+s").await.unwrap();

    let key = fixture
        .wait_event("ctrl+shift+s", "key", 0, |e| {
            e["name"] == "S" || e["name"] == "s"
        })
        .await;
    // Control (4) and Shift (1).
    assert_eq!(key["state"].as_u64().unwrap() & 5, 5, "{key}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cyrillic_layout_types_cyrillic_and_shortcuts_still_work() {
    let desktop = open(options_with_layouts(&["rs"])).await;
    let fixture = Fixture::launch(&desktop).await;
    focus_entry(&desktop, &fixture).await;
    let input = desktop.input();

    let cyrillic = "Здраво свете ЂђЖжЉљЊњЋћЏџ";
    let used = input
        .type_text(cyrillic, TypeOptions::default())
        .await
        .unwrap();
    assert_eq!(used, TypeMethod::Keys);
    fixture.wait_text("entry", cyrillic).await;

    // `a` is not in this layout, so ctrl+a goes out as the key at the US position.
    input.press_key("ctrl+a").await.unwrap();
    input.type_text("Ж", TypeOptions::default()).await.unwrap();
    fixture.wait_text("entry", "Ж").await;

    // A plain key the layout lacks is an error, not a dropped key.
    let e = input.press_key("v").await.unwrap_err();
    assert_eq!(e.code(), "key_unavailable");

    // Latin text needs the clipboard, and pasting needs ctrl+v on this layout.
    input.press_key("ctrl+a").await.unwrap();
    let used = input
        .type_text("Hello", TypeOptions::default())
        .await
        .unwrap();
    assert_eq!(used, TypeMethod::Paste);
    fixture.wait_text("entry", "Hello").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn serbian_latin_layout_types_its_letters_as_keys() {
    let desktop = open(options_with_layouts(&["rs+latin"])).await;
    let fixture = Fixture::launch(&desktop).await;
    focus_entry(&desktop, &fixture).await;

    let used = desktop
        .input()
        .type_text("Čačak šđž ćao", TypeOptions::default())
        .await
        .unwrap();

    assert_eq!(used, TypeMethod::Keys);
    fixture.wait_text("entry", "Čačak šđž ćao").await;
}
