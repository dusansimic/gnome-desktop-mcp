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
