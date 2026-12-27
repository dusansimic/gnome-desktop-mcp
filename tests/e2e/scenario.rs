//! The same walk through the tools for both protocol lifecycles, and the cases around it:
//! unknown desktops, bad arguments, and calls that run at the same time.

use std::time::{Duration, Instant};

use base64::Engine as _;
use serde_json::{Value, json};
use tempfile::tempdir;

use crate::client::{Flavor, Server};
use crate::fixture::Fixture;

const TOOLS: [&str; 21] = [
    "desktop_open",
    "desktop_status",
    "desktop_close",
    "app_launch",
    "window_activate",
    "pointer_position",
    "pointer_move",
    "pointer_click",
    "pointer_drag",
    "pointer_scroll",
    "type_text",
    "press_key",
    "screenshot",
    "record_start",
    "record_stop",
    "ui_find",
    "wait_for",
    "recipe_validate",
    "recipe_run",
    "recipe_status",
    "recipe_cancel",
];

fn png_size(image: &Value) -> (u32, u32) {
    assert_eq!(image["mimeType"], "image/png");
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(image["data"].as_str().unwrap())
        .expect("the image is base64");
    let decoded = image::load_from_memory(&bytes).expect("the image is a PNG");
    (decoded.width(), decoded.height())
}

fn scenario(flavor: Flavor) {
    let dir = tempdir().unwrap();
    let mut server = Server::start(flavor);

    // The tools, with a schema each.
    let listed = server.request("tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().expect("a tool list");
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, TOOLS);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert_eq!(tool["inputSchema"]["additionalProperties"], false, "{tool}");
        assert!(tool["description"].as_str().unwrap().len() > 20, "{tool}");
    }

    // Open: random id, one 1280x800 monitor, a log directory.
    let opened = server
        .call("desktop_open", json!({"env": {"LANG": "C.UTF-8"}}))
        .ok();
    let id = opened.structured["desktop_id"].as_str().unwrap().to_owned();
    assert!(id.starts_with("d-") && id.len() > 10, "{id}");
    assert_eq!(opened.structured["monitors"][0]["width"], 1280);
    assert_eq!(opened.structured["monitors"][0]["height"], 800);
    assert!(std::path::Path::new(opened.structured["log_dir"].as_str().unwrap()).is_dir());

    // Status of a fresh desktop.
    let status = server
        .call("desktop_status", json!({"desktop_id": id}))
        .ok();
    assert_eq!(status.structured["monitors"].as_array().unwrap().len(), 1);
    assert_eq!(status.structured["windows"], json!([]));
    assert_eq!(status.structured["recordings"], json!([]));

    // Launch the fixture app.
    let log = dir.path().join("fixture.jsonl");
    let fixture = Fixture::launch(&mut server, &id, &log);

    // Move, and read the position back with the window under it.
    let (bx, by) = fixture.center("button");
    server
        .call("pointer_move", json!({"desktop_id": id, "x": bx, "y": by}))
        .ok();
    let position = server
        .call("pointer_position", json!({"desktop_id": id}))
        .ok();
    assert_eq!(position.structured["x"], bx.round() as i64);
    assert_eq!(position.structured["y"], by.round() as i64);
    assert_eq!(position.structured["window"]["title"], "GDM Fixture");

    // Click the button; the app sees it.
    let clicks = fixture.events("click").len();
    server
        .call("pointer_click", json!({"desktop_id": id, "x": bx, "y": by}))
        .ok();
    fixture.wait_event("the click arrives", "click", clicks, |e| {
        e["widget"] == "button" && e["button"] == 1
    });

    // Type: letters with keys, and text that needs the clipboard.
    let (ex, ey) = fixture.center("entry");
    server
        .call("pointer_click", json!({"desktop_id": id, "x": ex, "y": ey}))
        .ok();
    let typed = server
        .call(
            "type_text",
            json!({"desktop_id": id, "text": "abc", "method": "keys"}),
        )
        .ok();
    assert_eq!(typed.structured["method"], "keys");
    fixture.wait_text("entry", "abc");
    server
        .call("press_key", json!({"desktop_id": id, "key": "ctrl+a"}))
        .ok();
    let typed = server
        .call("type_text", json!({"desktop_id": id, "text": "čćšđž 日本"}))
        .ok();
    assert_eq!(typed.structured["method"], "paste");
    fixture.wait_text("entry", "čćšđž 日本");

    // A screenshot: an image of the stated size, and its id works for points.
    let shot = server.call("screenshot", json!({"desktop_id": id})).ok();
    let images = shot.images();
    assert_eq!(images.len(), 1, "{}", shot.raw);
    let (w, h) = png_size(images[0]);
    assert_eq!(
        (w, h),
        (
            shot.structured["width"].as_u64().unwrap() as u32,
            shot.structured["height"].as_u64().unwrap() as u32
        )
    );
    assert_eq!((w, h), (1280, 800));
    assert_eq!(shot.structured["settled"], true);
    server
        .call(
            "pointer_move",
            json!({"desktop_id": id, "x": 10, "y": 20, "shot_id": shot.structured["shot_id"]}),
        )
        .ok();
    let position = server
        .call("pointer_position", json!({"desktop_id": id}))
        .ok();
    assert_eq!(
        (
            position.structured["x"].as_i64(),
            position.structured["y"].as_i64()
        ),
        (Some(10), Some(20))
    );

    // Record a click's effect, stop, and check the file, the link and the frames.
    let file = dir.path().join("e2e.webm");
    let started = server
        .call(
            "record_start",
            json!({"desktop_id": id, "path": file, "max_duration": 60}),
        )
        .ok();
    assert_eq!(started.structured["path"], file.to_str().unwrap());
    let rec_id = started.structured["recording_id"]
        .as_str()
        .unwrap()
        .to_owned();
    server
        .call("pointer_click", json!({"desktop_id": id, "x": bx, "y": by}))
        .ok();
    server
        .call(
            "wait_for",
            json!({"desktop_id": id, "still_ms": 300, "timeout": 10}),
        )
        .ok();
    let stopped = server
        .call(
            "record_stop",
            json!({"desktop_id": id, "recording_id": rec_id, "frames": 3}),
        )
        .ok();
    assert_eq!(stopped.structured["path"], file.to_str().unwrap());
    assert_eq!(stopped.structured["stop_reason"], "requested");
    assert!(stopped.structured["frames"].as_u64().unwrap() > 0);
    assert!(std::fs::metadata(&file).unwrap().len() > 0);
    let link = stopped
        .content
        .iter()
        .find(|c| c["type"] == "resource_link")
        .unwrap_or_else(|| panic!("no resource link: {}", stopped.raw));
    assert_eq!(link["uri"], format!("file://{}", file.display()));
    assert_eq!(link["mimeType"], "video/webm");
    assert_eq!(stopped.images().len(), 3);
    for image in stopped.images() {
        assert_eq!(png_size(image), (1280, 800));
    }

    // Close; the id is unknown afterwards.
    let closed = server.call("desktop_close", json!({"desktop_id": id})).ok();
    assert_eq!(closed.structured["closed"], true);
    assert_eq!(closed.structured["recordings"], json!([]));
    let again = server.call("desktop_status", json!({"desktop_id": id}));
    assert_eq!(again.error_code(), "unknown_desktop");
}

#[test]
fn the_scenario_works_for_clients_without_a_handshake() {
    scenario(Flavor::Stateless);
}

#[test]
fn the_scenario_works_for_clients_that_initialize() {
    scenario(Flavor::Handshake);
}

#[test]
fn a_stateless_client_can_discover_the_server() {
    let mut server = Server::start(Flavor::Stateless);
    let reply = server.request("server/discover", json!({}));
    let result = &reply["result"];
    assert_eq!(
        result["_meta"]["io.modelcontextprotocol/serverInfo"]["name"], "gnome-desktop-mcp",
        "{reply}"
    );
    assert!(result["capabilities"]["tools"].is_object(), "{reply}");
    assert!(
        result["instructions"]
            .as_str()
            .unwrap()
            .contains("desktop_open"),
        "{reply}"
    );
    assert!(
        result["supportedVersions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v == "2026-07-28"),
        "{reply}"
    );
}

#[test]
fn a_handshake_client_gets_the_instructions_and_server_name() {
    let mut server = Server::start(Flavor::Handshake);
    // `start` did the handshake; ask again to read the reply it checked.
    let reply = server.request(
        "initialize",
        json!({
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "e2e", "version": "0"},
        }),
    );
    assert_eq!(reply["result"]["serverInfo"]["name"], "gnome-desktop-mcp");
    assert!(reply["result"]["capabilities"]["tools"].is_object());
    assert!(
        reply["result"]["instructions"]
            .as_str()
            .unwrap()
            .contains("untrusted")
    );
}

#[test]
fn an_unknown_desktop_id_is_a_tool_error_with_a_hint() {
    for flavor in Flavor::ALL {
        let mut server = Server::start(flavor);
        for tool in ["desktop_status", "desktop_close", "pointer_position"] {
            let result = server.call(tool, json!({"desktop_id": "d-0000000000000000"}));
            assert_eq!(result.error_code(), "unknown_desktop", "{tool}");
            assert!(result.structured["message"].as_str().unwrap().len() > 5);
            assert!(
                result.structured["hint"]
                    .as_str()
                    .unwrap()
                    .contains("desktop_open"),
                "{}",
                result.raw
            );
            // Clients that only read the text still get the whole story.
            assert!(
                result.content[0]["text"]
                    .as_str()
                    .unwrap()
                    .contains("unknown_desktop"),
                "{}",
                result.raw
            );
        }
    }
}

#[test]
fn bad_arguments_are_tool_errors_and_a_bad_tool_name_is_a_protocol_error() {
    for flavor in Flavor::ALL {
        let mut server = Server::start(flavor);
        let cases = [
            ("desktop_open", json!({"size": "huge"})),
            ("desktop_open", json!({"size": "0x0"})),
            ("desktop_open", json!({"scale": 9})),
            ("desktop_open", json!({"colour": "red"})),
            ("desktop_open", json!({"env": {"HOME": "/tmp"}})),
            ("desktop_status", json!({})),
            ("desktop_status", json!({"desktop_id": 7})),
            (
                "pointer_click",
                json!({"desktop_id": "d-x", "x": "left", "y": 1}),
            ),
            (
                "pointer_click",
                json!({"desktop_id": "d-x", "x": 1, "y": 1, "count": 9}),
            ),
            ("wait_for", json!({"desktop_id": "d-x"})),
            (
                "wait_for",
                json!({"desktop_id": "d-x", "window_title": "a", "still_ms": 5}),
            ),
            (
                "app_launch",
                json!({"desktop_id": "d-x", "app_id": "a", "command": ["b"]}),
            ),
            (
                "record_stop",
                json!({"desktop_id": "d-x", "recording_id": "r", "frames": 99}),
            ),
        ];
        for (tool, arguments) in cases {
            let result = server.call(tool, arguments.clone());
            assert_eq!(
                result.error_code(),
                "invalid_argument",
                "{tool} {arguments}: {}",
                result.raw
            );
            assert!(result.structured["message"].as_str().unwrap().len() > 5);
        }

        let reply = server.request(
            "tools/call",
            json!({"name": "no_such_tool", "arguments": {}}),
        );
        assert!(reply["error"]["code"].is_i64(), "{reply}");
        assert!(reply.get("result").is_none(), "{reply}");
    }
}

#[test]
fn a_slow_open_does_not_block_other_calls() {
    let mut server = Server::start(Flavor::Stateless);
    let first = server.open_desktop();

    let slow = server.send_call("desktop_open", json!({"env": {"LANG": "C.UTF-8"}}));
    let started = Instant::now();
    let status = server
        .call("desktop_status", json!({"desktop_id": first}))
        .ok();
    assert_eq!(status.structured["monitors"].as_array().unwrap().len(), 1);
    let screenshot = server.call("screenshot", json!({"desktop_id": first})).ok();
    assert_eq!(screenshot.images().len(), 1);
    let quick = started.elapsed();
    assert!(
        server.result_within(slow, Duration::ZERO).is_none(),
        "the second desktop was open before the first calls were answered ({quick:?}), so this proved nothing"
    );

    let second = server.result(slow).ok().structured["desktop_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(first, second);
    for id in [first, second] {
        server.call("desktop_close", json!({"desktop_id": id})).ok();
    }
}

#[test]
fn a_client_cancel_of_a_long_drag_releases_the_button_and_calls_overlap() {
    let dir = tempdir().unwrap();
    let mut server = Server::start(Flavor::Stateless);
    let id = server.open_desktop();
    let fixture = Fixture::launch(&mut server, &id, &dir.path().join("fixture.jsonl"));
    let (bx, by) = fixture.center("button");
    let (tx, ty) = fixture.center("drop-target");

    let started = Instant::now();
    let drag = server.send_call(
        "pointer_drag",
        json!({
            "desktop_id": id,
            "from": {"x": bx, "y": by},
            "to": {"x": tx, "y": ty},
            "duration": 20,
        }),
    );
    fixture.wait_event("the drag presses the button", "click", 0, |e| {
        e["widget"] == "button"
    });

    // A screenshot works while the drag runs.
    let shot = server.call("screenshot", json!({"desktop_id": id})).ok();
    assert_eq!(shot.images().len(), 1);
    assert!(server.result_within(drag, Duration::ZERO).is_none());

    server.cancel(drag);
    fixture.wait_event("the release after the cancel", "release", 0, |e| {
        e["widget"] == "button"
    });
    assert!(
        started.elapsed() < Duration::from_secs(15),
        "the drag went on after the cancel"
    );

    // The server is fine, and the button is not stuck: a click lands as a click.
    let clicks = fixture.events("click").len();
    server
        .call("pointer_click", json!({"desktop_id": id, "x": bx, "y": by}))
        .ok();
    fixture.wait_event("a click after the cancel", "click", clicks, |e| {
        e["widget"] == "button"
    });
    server.call("desktop_close", json!({"desktop_id": id})).ok();
}
