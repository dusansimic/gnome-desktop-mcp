//! How the server ends: nothing may be left behind, whatever way it goes. The server runs
//! with its own runtime and temp directories, so what is left can be seen, and the
//! developer's session is not involved.

use std::process::Command;
use std::time::Duration;

use serde_json::json;
use tempfile::tempdir;

use crate::client::{Flavor, Private, Server, eventually};
use crate::fixture::Fixture;

const EXIT: Duration = Duration::from_secs(60);

/// A server with two desktops, an app, a running recording and one that ended on its own.
fn busy_server(private: &Private, dir: &std::path::Path) -> (Server, Vec<std::path::PathBuf>) {
    let mut server = Server::start_with(Flavor::Stateless, Some(private));
    let first = server.open_desktop();
    let second = server.open_desktop();
    Fixture::launch(&mut server, &first, &dir.join("fixture.jsonl"));

    let running = dir.join("running.webm");
    let short = dir.join("short.webm");
    server
        .call(
            "record_start",
            json!({"desktop_id": first, "path": running, "max_duration": 600}),
        )
        .ok();
    server
        .call(
            "record_start",
            json!({"desktop_id": second, "path": short, "max_duration": 1}),
        )
        .ok();
    // The second recording ends by itself and waits to be collected.
    eventually(
        "a recording ends by itself",
        Duration::from_secs(30),
        || {
            let status = server
                .call("desktop_status", json!({"desktop_id": second}))
                .ok();
            (status.structured["recordings"][0]["state"] == "ended").then_some(())
        },
    );
    assert!(
        !private.leftovers().is_empty(),
        "the desktops are there before the end"
    );
    (server, vec![running, short])
}

pub fn assert_finished(file: &std::path::Path) {
    let probe = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(file)
        .output()
        .expect("ffprobe is installed");
    let duration: f64 = String::from_utf8_lossy(&probe.stdout)
        .trim()
        .parse()
        .unwrap_or_else(|_| panic!("{file:?} is not a finished video: {probe:?}"));
    assert!(duration > 0.0, "{file:?}");
}

#[test]
fn closing_stdin_closes_every_desktop_and_leaves_nothing() {
    let private = Private::new();
    let dir = tempdir().unwrap();
    let (mut server, files) = busy_server(&private, dir.path());

    server.close_stdin();
    let status = server.wait_exit(EXIT);

    assert!(status.success(), "{status:?}\n{}", server.log());
    private.wait_clean(Duration::from_secs(10));
    for file in files {
        assert_finished(&file);
    }
}

#[test]
fn sigterm_closes_every_desktop_and_leaves_nothing() {
    let private = Private::new();
    let dir = tempdir().unwrap();
    let (mut server, files) = busy_server(&private, dir.path());

    server.terminate();
    let status = server.wait_exit(EXIT);

    assert!(status.success(), "{status:?}\n{}", server.log());
    private.wait_clean(Duration::from_secs(10));
    for file in files {
        assert_finished(&file);
    }
}

#[test]
fn nothing_but_the_protocol_goes_to_stdout_and_typed_text_is_not_logged() {
    let private = Private::new();
    let dir = tempdir().unwrap();
    let mut server = Server::start_with(Flavor::Stateless, Some(&private));
    let id = server.open_desktop();
    let fixture = Fixture::launch(&mut server, &id, &dir.path().join("fixture.jsonl"));
    let (x, y) = fixture.center("entry");
    server
        .call("pointer_click", json!({"desktop_id": id, "x": x, "y": y}))
        .ok();
    server
        .call(
            "type_text",
            json!({"desktop_id": id, "text": "hunter2-secret", "method": "keys"}),
        )
        .ok();
    server.call("desktop_close", json!({"desktop_id": id})).ok();
    server.close_stdin();
    server.wait_exit(EXIT);
    // The reader thread fails the test on any line of stdout that is not JSON.
    assert!(!server.log().contains("hunter2-secret"), "{}", server.log());
}

#[test]
fn a_desktop_open_that_the_client_cancels_leaves_nothing_behind() {
    let private = Private::new();
    // Different delays cancel at different phases of the start.
    for delay in [20, 300, 800] {
        let mut server = Server::start_with(Flavor::Stateless, Some(&private));
        let call = server.send_call("desktop_open", json!({"env": {"LANG": "C.UTF-8"}}));
        if let Some(early) = server.result_within(call, Duration::from_millis(delay)) {
            // Too quick to cancel: the desktop is open. Close it and try the next delay.
            let id = early.ok().structured["desktop_id"]
                .as_str()
                .unwrap()
                .to_owned();
            server.call("desktop_close", json!({"desktop_id": id})).ok();
            private.wait_clean(Duration::from_secs(20));
            continue;
        }
        server.cancel(call);
        // The server is still running; the half-open desktop must be gone anyway.
        private.wait_clean(Duration::from_secs(30));

        // And the server is still fine: it opens a desktop and closes it.
        let id = server.open_desktop();
        server.call("desktop_close", json!({"desktop_id": id})).ok();
        private.wait_clean(Duration::from_secs(20));
        server.close_stdin();
        assert!(server.wait_exit(EXIT).success(), "{}", server.log());
    }
}

#[test]
fn a_fifth_desktop_is_refused_and_a_closed_one_frees_its_slot() {
    let mut server = Server::start(Flavor::Handshake);
    let ids: Vec<_> = (0..4).map(|_| server.open_desktop()).collect();
    let refused = server.call("desktop_open", json!({}));
    assert_eq!(refused.error_code(), "too_many_desktops");

    server
        .call("desktop_close", json!({"desktop_id": ids[0]}))
        .ok();
    let id = server.open_desktop();
    for id in ids.iter().skip(1).chain([&id]) {
        server.call("desktop_close", json!({"desktop_id": id})).ok();
    }
}
