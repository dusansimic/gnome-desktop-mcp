//! Finding widgets and acting on them through the tools, over raw JSON-RPC.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::tempdir;

use crate::client::{Flavor, Server, eventually};
use crate::fixture::Fixture;

fn centre(element: &Value) -> (i64, i64) {
    let c = &element["center"];
    (c["x"].as_i64().unwrap(), c["y"].as_i64().unwrap())
}

/// The frame of a window, from `desktop_status`.
fn frame_of(server: &mut Server, desktop_id: &str, window_id: u64) -> Option<[i64; 4]> {
    let status = server
        .call("desktop_status", json!({"desktop_id": desktop_id}))
        .ok();
    status.structured["windows"]
        .as_array()?
        .iter()
        .find(|w| w["id"] == window_id)
        .map(|w| ["x", "y", "width", "height"].map(|k| w["frame"][k].as_i64().unwrap()))
}

#[test]
fn a_button_is_found_by_name_after_its_window_moved_and_clicking_it_changes_the_label() {
    let dir = tempdir().unwrap();
    let mut server = Server::start(Flavor::Stateless);
    let id = server.open_desktop();
    let fixture = Fixture::launch(&mut server, &id, &dir.path().join("fixture.jsonl"));

    let found = server
        .call(
            "ui_find",
            json!({"desktop_id": id, "role": "push button", "name": "PRESS"}),
        )
        .ok();
    let buttons = found.structured["elements"].as_array().unwrap();
    assert_eq!(buttons.len(), 1, "{}", found.raw);
    let button = &buttons[0];
    assert_eq!(button["role"], "button");
    assert_eq!(button["name"], "Press me");
    assert_eq!(button["window_id"], fixture.window_id);
    assert_eq!(found.structured["truncated"], false);
    let states = button["states"].as_array().unwrap();
    assert!(states.contains(&json!("showing")) && states.contains(&json!("enabled")));
    let (bx, by) = fixture.center("button");
    let (cx, cy) = centre(button);
    assert!(
        (cx as f64 - bx).abs() <= 1.5 && (cy as f64 - by).abs() <= 1.5,
        "found ({cx}, {cy}), the fixture says ({bx}, {by})"
    );
    // Its text is untrusted app content, and the tool says so.
    assert!(found.structured.get("timed_out").is_none(), "{}", found.raw);

    // Drag the window by its title bar, and look again.
    let [fx, fy, _, _] = fixture.frame();
    server
        .call(
            "pointer_drag",
            json!({
                "desktop_id": id,
                "from": {"x": fx + 100, "y": fy + 15},
                "to": {"x": fx + 220, "y": fy + 85},
                "duration": 0.4,
            }),
        )
        .ok();
    let moved = eventually("the window to move", Duration::from_secs(15), || {
        let frame = frame_of(&mut server, &id, fixture.window_id)?;
        (frame[..2] == [fx + 120, fy + 70]).then_some(frame)
    });
    server
        .call(
            "wait_for",
            json!({"desktop_id": id, "still_ms": 500, "timeout": 10}),
        )
        .ok();
    assert_eq!(moved[..2], [fx + 120, fy + 70]);
    let again = server
        .call(
            "ui_find",
            json!({"desktop_id": id, "window_id": fixture.window_id, "role": "button", "name": "press me"}),
        )
        .ok();
    let (nx, ny) = centre(&again.structured["elements"][0]);
    assert_eq!((nx - cx, ny - cy), (120, 70), "{}", again.raw);

    // The status label, before the clicks.
    let status = server
        .call(
            "ui_find",
            json!({"desktop_id": id, "window_id": fixture.window_id, "role": "label", "text": "idle"}),
        )
        .ok();
    assert_eq!(
        status.structured["elements"][0]["text"], "idle",
        "{}",
        status.raw
    );
    let status_id = status.structured["elements"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Click it by filters, and by id.
    let clicked = server
        .call(
            "pointer_click",
            json!({"desktop_id": id, "element": {"role": "button", "name": "press me"}}),
        )
        .ok();
    assert_eq!(
        (
            clicked.structured["x"].as_i64(),
            clicked.structured["y"].as_i64()
        ),
        (Some(nx), Some(ny))
    );
    assert_eq!(clicked.structured["element"]["name"], "Press me");
    fixture.wait_event("the click arrives", "click", 0, |e| {
        e["widget"] == "button" && e["button"] == 1
    });
    let element_id = again.structured["elements"][0]["id"].as_str().unwrap();
    server
        .call(
            "pointer_click",
            json!({"desktop_id": id, "element": {"id": element_id}}),
        )
        .ok();
    fixture.wait_event("the second click", "click", 1, |e| e["widget"] == "button");

    // The label says so, and waiting on its text works.
    let waited = server
        .call(
            "wait_for",
            json!({
                "desktop_id": id,
                "element_text": {"element": {"id": status_id}, "contains": "clicked 2"},
                "timeout": 10,
            }),
        )
        .ok();
    assert_eq!(waited.structured["matched"], true, "{}", waited.raw);
    assert_eq!(waited.structured["element"]["text"], "clicked 2");
    let label = server
        .call(
            "ui_find",
            json!({"desktop_id": id, "role": "label", "text": "clicked"}),
        )
        .ok();
    assert_eq!(label.structured["elements"][0]["text"], "clicked 2");

    // A wait that does not match is a normal result.
    let started = Instant::now();
    let missed = server
        .call(
            "wait_for",
            json!({
                "desktop_id": id,
                "element_text": {"element": {"id": status_id}, "contains": "clicked 99"},
                "timeout": 1,
            }),
        )
        .ok();
    assert_eq!(missed.structured["matched"], false);
    assert!(started.elapsed() >= Duration::from_secs(1));
    server.call("desktop_close", json!({"desktop_id": id})).ok();
}

#[test]
fn element_errors_have_codes_and_hints_and_passwords_stay_hidden() {
    let dir = tempdir().unwrap();
    let mut server = Server::start(Flavor::Handshake);
    let id = server.open_desktop();
    let fixture = Fixture::launch_with(
        &mut server,
        &id,
        &dir.path().join("fixture.jsonl"),
        &[("GDM_FIXTURE_EXTRAS", "1")],
    );

    let missing = server.call(
        "pointer_click",
        json!({"desktop_id": id, "element": {"role": "button", "name": "no such button"}}),
    );
    assert_eq!(missing.error_code(), "element_not_found", "{}", missing.raw);
    assert!(
        missing.structured["hint"]
            .as_str()
            .unwrap()
            .contains("ui_find")
    );
    assert!(fixture.events("click").is_empty());

    let ambiguous = server.call(
        "pointer_move",
        json!({"desktop_id": id, "element": {"role": "label"}}),
    );
    assert_eq!(
        ambiguous.error_code(),
        "element_ambiguous",
        "{}",
        ambiguous.raw
    );

    // Invalid arguments: no filter, an id with filters, a point with an element.
    for (tool, arguments) in [
        ("ui_find", json!({"desktop_id": id})),
        (
            "ui_find",
            json!({"desktop_id": id, "role": "button", "limit": 0}),
        ),
        ("ui_find", json!({"desktop_id": id, "role": "no such role"})),
        (
            "pointer_click",
            json!({"desktop_id": id, "element": {"id": "x", "role": "button"}}),
        ),
        (
            "pointer_click",
            json!({"desktop_id": id, "x": 1, "y": 2, "element": {"role": "button"}}),
        ),
        (
            "wait_for",
            json!({"desktop_id": id, "window_gone": 1, "element_appears": {"role": "button"}}),
        ),
        ("wait_for", json!({"desktop_id": id, "element_appears": {}})),
        (
            "wait_for",
            json!({"desktop_id": id, "window_gone": 1, "timeout": 26}),
        ),
    ] {
        let result = server.call(tool, arguments.clone());
        assert_eq!(
            result.error_code(),
            "invalid_argument",
            "{tool} {arguments}: {}",
            result.raw
        );
    }

    // The password field: found, with a marker and no text anywhere in the reply.
    let found = server
        .call(
            "ui_find",
            json!({"desktop_id": id, "window_id": fixture.window_id, "role": "password text"}),
        )
        .ok();
    let field = &found.structured["elements"][0];
    assert_eq!(field["text_hidden"], true, "{}", found.raw);
    assert!(field.get("text").is_none());
    let everything = server
        .call(
            "ui_find",
            json!({"desktop_id": id, "window_id": fixture.window_id, "include_hidden": true, "limit": 100}),
        )
        .ok();
    assert!(
        !everything.raw.to_string().contains("s3cret"),
        "the password leaked"
    );
    assert_eq!(everything.structured["truncated"], true);

    // Elements that come and go.
    server
        .call(
            "pointer_click",
            json!({"desktop_id": id, "element": {"role": "button", "name": "spawn label"}}),
        )
        .ok();
    let shown = server
        .call(
            "wait_for",
            json!({"desktop_id": id, "element_appears": {"role": "label", "name": "spawned"}, "timeout": 10}),
        )
        .ok();
    assert_eq!(shown.structured["matched"], true, "{}", shown.raw);
    let label_id = shown.structured["element"]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let gone = server
        .call(
            "wait_for",
            json!({"desktop_id": id, "element_gone": {"id": label_id}, "timeout": 10}),
        )
        .ok();
    assert_eq!(gone.structured["matched"], true, "{}", gone.raw);
    let stale = server.call(
        "pointer_click",
        json!({"desktop_id": id, "element": {"id": label_id}}),
    );
    assert_eq!(stale.error_code(), "element_gone", "{}", stale.raw);
    server.call("desktop_close", json!({"desktop_id": id})).ok();
}
