//! A real application: GNOME Text Editor, started by its desktop file id.

use serde_json::json;
use tempfile::tempdir;

use crate::client::{Flavor, Server};
use crate::fixture::Fixture;

const LINE: &str = "Zdravo, svete: čćšđž ČĆŠĐŽ";

#[test]
fn text_with_serbian_letters_typed_into_text_editor_reads_back_through_the_clipboard() {
    let dir = tempdir().unwrap();
    let mut server = Server::start(Flavor::Stateless);
    let id = server.open_desktop();

    let launched = server
        .call(
            "app_launch",
            json!({"desktop_id": id, "app_id": "org.gnome.TextEditor"}),
        )
        .ok();
    assert_eq!(
        launched.structured["window"]["app_id"], "org.gnome.TextEditor",
        "{}",
        launched.raw
    );

    // The editor has an empty document and the focus. Type, select all, copy.
    server
        .call("type_text", json!({"desktop_id": id, "text": LINE}))
        .ok();
    server
        .call(
            "wait_for",
            json!({"desktop_id": id, "still_ms": 300, "timeout": 10}),
        )
        .ok();
    server
        .call("press_key", json!({"desktop_id": id, "key": "ctrl+a"}))
        .ok();
    server
        .call("press_key", json!({"desktop_id": id, "key": "ctrl+c"}))
        .ok();

    // Read the clipboard back by pasting it into another app that reports its text.
    let fixture = Fixture::launch(&mut server, &id, &dir.path().join("fixture.jsonl"));
    let (x, y) = fixture.center("entry");
    server
        .call("pointer_click", json!({"desktop_id": id, "x": x, "y": y}))
        .ok();
    server
        .call("press_key", json!({"desktop_id": id, "key": "ctrl+v"}))
        .ok();
    fixture.wait_text("entry", LINE);

    server.call("desktop_close", json!({"desktop_id": id})).ok();
}

#[test]
fn the_text_of_text_editor_is_found_and_waited_for_through_accessibility() {
    let mut server = Server::start(Flavor::Stateless);
    let id = server.open_desktop();
    let launched = server
        .call(
            "app_launch",
            json!({"desktop_id": id, "app_id": "org.gnome.TextEditor"}),
        )
        .ok();
    let window_id = launched.structured["window"]["id"].as_u64().unwrap();

    let started = std::time::Instant::now();
    let found = crate::client::eventually(
        "the text field of the editor",
        std::time::Duration::from_secs(20),
        || {
            let found = server
                .call(
                    "ui_find",
                    json!({"desktop_id": id, "window_id": window_id, "role": "text"}),
                )
                .ok();
            (!found.structured["elements"].as_array()?.is_empty()).then_some(found)
        },
    );
    println!(
        "ui_find in Text Editor, as a client sees it: {} ms",
        started.elapsed().as_millis()
    );
    assert_eq!(
        found.structured["elements"][0]["states"]
            .as_array()
            .map(|s| s.contains(&json!("editable"))),
        Some(true),
        "{}",
        found.raw
    );

    // Typed text shows in the field; the Serbian letters survive the way through.
    server
        .call("type_text", json!({"desktop_id": id, "text": LINE}))
        .ok();
    let waited = server
        .call(
            "wait_for",
            json!({
                "desktop_id": id,
                "element_text": {"element": {"window_id": window_id, "role": "text"}, "contains": "ČĆŠĐŽ"},
                "timeout": 10,
            }),
        )
        .ok();
    assert_eq!(waited.structured["matched"], true, "{}", waited.raw);
    server.call("desktop_close", json!({"desktop_id": id})).ok();
}
