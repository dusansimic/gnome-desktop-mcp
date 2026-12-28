//! Live mode against a headless Shell that each test starts itself (see `live_support`).
//! Nothing here touches a real session: every target passes `live_guard` first.

use std::time::Duration;

use gnome_desktop_mcp::capture::screenshot::ScreenshotOptions;
use gnome_desktop_mcp::desktop::{Desktop, LivePolicy, Registry};
use gnome_desktop_mcp::input::clipboard::{Clipboard, Policy, Saved};
use gnome_desktop_mcp::input::{Button, TypeMethod, TypeOptions};
use gnome_desktop_mcp::mcp::Server;
use gnome_desktop_mcp::shell;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::cancel::cancel_a_paste_at_its_key;
use crate::clipboard::copy_old;
use crate::live_support::{Harness, KillOnDrop, harness, harness_with_closer, is_running};
use crate::support::{Fixture, GREEN, WAIT, shot_colour};

fn paste() -> TypeOptions {
    TypeOptions {
        method: TypeMethod::Paste,
        terminal: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn attach_move_click_type_screenshot_record_and_close_leave_the_session_as_it_was() {
    let h = harness().await;
    let settings_before = h.settings();
    let windows_before = h.shell.windows().await.unwrap().len();
    let videos = tempfile::tempdir().unwrap();

    let live = h.open_live().await;
    assert!(live.is_live());
    assert!(
        live.shell_pid().is_none(),
        "a live desktop has no Shell of ours"
    );
    assert_eq!(
        live.monitors().len(),
        h.shell.monitors().len(),
        "both see the monitors of the one Shell"
    );

    // An application that the agent starts on the live desktop.
    let fixture = Fixture::launch(&live).await;
    let _cleanup = KillOnDrop(fixture.pid);
    let input = live.input();

    // Move, then click, by logical position.
    let (x, y) = fixture.center("button");
    let at = input.move_pointer(x, y, None).await.unwrap();
    assert_eq!(at, (x as i32, y as i32));
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    fixture
        .wait_event("a click on the button", "click", 0, |e| {
            e["widget"] == "button"
        })
        .await;

    // Typing: ASCII goes through key events on a live desktop, and arrives whole.
    let (ex, ey) = fixture.center("entry");
    input.click(ex, ey, Button::Left, 1, &[]).await.unwrap();
    let text = "Live typing, line 1; fine.";
    let method = input.type_text(text, TypeOptions::default()).await.unwrap();
    assert_eq!(
        method,
        TypeMethod::Keys,
        "a live desktop is never pasted into on its own"
    );
    fixture.wait_text("entry", text).await;

    // The screenshot shows what the click did.
    let shot = live.screenshot(ScreenshotOptions::default()).await.unwrap();
    assert_eq!(shot_colour(&shot, fixture.rect("indicator")), Some(GREEN));

    // A recording, finished by hand.
    let file = videos.path().join("live.webm");
    live.record_start(gnome_desktop_mcp::capture::record::RecordOptions {
        path: Some(file.clone()),
        ..Default::default()
    })
    .await
    .unwrap();
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    let recording = live
        .record_stop(&recorded_id(&live).await, 1)
        .await
        .unwrap();
    assert!(recording.path.exists());

    // A recording that nobody collects is finished by close.
    let second = videos.path().join("second.webm");
    live.record_start(gnome_desktop_mcp::capture::record::RecordOptions {
        path: Some(second.clone()),
        ..Default::default()
    })
    .await
    .unwrap();
    let report = live.close().await;
    assert_eq!(report.recordings.len(), 1);
    assert!(second.metadata().unwrap().len() > 0);

    // The session is as it was: the Shell runs, the application runs and still takes input,
    // the windows are all there, and no setting was written.
    assert!(h.shell_answers().await);
    assert!(
        is_running(fixture.pid),
        "an application of the live desktop survives close"
    );
    let windows = h.shell.windows().await.unwrap();
    assert_eq!(windows.len(), windows_before + 1);
    let skipped = fixture.events_of("click").len();
    let (x, y) = fixture.center("button");
    h.shell
        .input()
        .click(x, y, Button::Left, 1, &[])
        .await
        .unwrap();
    fixture
        .wait_event(
            "a click after the live desktop closed",
            "click",
            skipped,
            |_| true,
        )
        .await;
    assert_eq!(
        h.settings(),
        settings_before,
        "live mode writes no settings"
    );
}

/// The id of the one recording that runs.
async fn recorded_id(live: &Desktop) -> String {
    live.recordings().await.pop().expect("a recording runs").id
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_application_started_on_a_live_desktop_runs_in_a_session_of_its_own() {
    let h = harness().await;
    let live = h.open_live().await;
    let fixture = Fixture::launch(&live).await;
    let _cleanup = KillOnDrop(fixture.pid);

    // Own session: it does not share the group of the server, so it does not get the
    // signals that go to that group, and nothing watches it.
    let stat = std::fs::read_to_string(format!("/proc/{}/stat", fixture.pid)).unwrap();
    let fields: Vec<&str> = stat
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .collect();
    let (pgrp, session): (u32, u32) = (fields[2].parse().unwrap(), fields[3].parse().unwrap());
    assert_eq!(pgrp, fixture.pid, "it leads its own group");
    assert_eq!(session, fixture.pid, "it leads its own session");

    // It has the environment of the session, with the bus of the Shell.
    let environ = std::fs::read(format!("/proc/{}/environ", fixture.pid)).unwrap();
    let environ = String::from_utf8_lossy(&environ);
    assert!(
        environ
            .split('\0')
            .any(|v| v == format!("DBUS_SESSION_BUS_ADDRESS={}", h.bus_address())),
        "{environ}"
    );

    live.close().await;
    assert!(is_running(fixture.pid));
    assert!(
        h.shell
            .windows()
            .await
            .unwrap()
            .iter()
            .any(|w| w.pid == fixture.pid as i32)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_clipboard_text_is_back_after_an_explicit_paste_on_a_live_desktop() {
    let h = harness().await;
    let live = h.open_live().await;
    let fixture = Fixture::launch(&live).await;
    let _cleanup = KillOnDrop(fixture.pid);
    let (x, y) = fixture.center("entry");
    let input = live.input();
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();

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

    // Text that the layout cannot type is not pasted on its own on a live desktop ...
    let e = input
        .type_text("NEW čćž", TypeOptions::default())
        .await
        .unwrap_err();
    assert_eq!(e.code(), "key_unavailable");
    fixture.wait_text("entry", "OLD").await;

    // ... but an explicit paste works, and puts the old text back.
    let used = input.type_text("NEW čćž", paste()).await.unwrap();
    assert_eq!(used, TypeMethod::Paste);
    fixture.wait_text("entry", "NEW čćž").await;
    input.press_key("ctrl+a").await.unwrap();
    input.press_key("ctrl+v").await.unwrap();
    fixture.wait_text("entry", "OLD").await;
    live.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_on_the_clipboard_is_back_after_a_paste() {
    let h = harness().await;
    let live = h.open_live().await;
    let fixture = Fixture::launch_with(&live, &[("GDM_FIXTURE_COPY_IMAGE", "1")]).await;
    let _cleanup = KillOnDrop(fixture.pid);
    let input = live.input();
    let (x, y) = fixture.center("entry");
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    input.press_key("F9").await.unwrap();
    fixture
        .wait_event("the picture is on the clipboard", "copied", 0, |e| {
            e["local"] == true && formats_of(e).contains(&"image/png".to_owned())
        })
        .await;
    let seen = fixture.events_of("clipboard").len();

    input.type_text("pasted text", paste()).await.unwrap();
    fixture.wait_text("entry", "pasted text").await;

    // The picture is offered again, by our session now, and the text is gone from the offer.
    let restored = fixture
        .wait_event("the picture is restored", "clipboard", seen, |e| {
            e["local"] == false && formats_of(e).contains(&"image/png".to_owned())
        })
        .await;
    assert!(!formats_of(&restored).contains(&"text/plain;charset=utf-8".to_owned()));
    live.close().await;
}

/// What the clipboard of the Shell holds now, as a program that starts afterwards sees it:
/// a new live desktop reads it (and is closed again, so it changes nothing).
async fn clipboard_of(h: &Harness) -> Saved {
    let reader = h.open_live().await;
    let session = reader.input().session();
    let mut clipboard = Clipboard::enable(session).await.unwrap();
    let saved = clipboard.save(session, Policy::Keep).await.unwrap();
    drop(clipboard);
    reader.close().await;
    saved
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_clipboard_text_survives_the_end_of_a_live_desktop_after_a_paste() {
    let h = harness().await;
    let live = h.open_live().await;
    let fixture = Fixture::launch(&live).await;
    let _cleanup = KillOnDrop(fixture.pid);
    let (x, y) = fixture.center("entry");
    let input = live.input();
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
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
    input.type_text("NEW čćž", paste()).await.unwrap();
    // Close at once: the copy that Mutter keeps must be complete by now.
    let seen = fixture.events_of("clipboard").len();
    live.close().await;
    fixture.wait_text("entry", "NEW čćž").await;

    // Mutter took the clipboard over with the copy that it made of what we put back.
    fixture
        .wait_event("Mutter takes the clipboard over", "clipboard", seen, |e| {
            formats_of(e).contains(&"text/plain;charset=utf-8".to_owned())
        })
        .await;
    assert_eq!(
        clipboard_of(&h).await,
        Saved::Text("OLD".to_owned()),
        "the text of the user is on the clipboard after the live desktop closed"
    );

    // A person can paste it.
    let again = h.open_live().await;
    again
        .input()
        .click(x, y, Button::Left, 1, &[])
        .await
        .unwrap();
    again.input().press_key("ctrl+a").await.unwrap();
    again.input().press_key("ctrl+v").await.unwrap();
    fixture.wait_text("entry", "OLD").await;
    again.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_live_desktop_during_a_paste_gives_the_new_text_and_keeps_the_old_clipboard() {
    let h = harness().await;
    let live = h.open_live().await;
    // The application is still busy with Ctrl+V when the live desktop is closed.
    let fixture = Fixture::launch_with(&live, &[("GDM_FIXTURE_PASTE_STALL_MS", "600")]).await;
    let _cleanup = KillOnDrop(fixture.pid);
    copy_old(&live, &fixture, "copied").await;
    live.input()
        .type_text("x", TypeOptions::default())
        .await
        .unwrap();
    fixture.wait_text("entry", "x").await;
    let marker = fixture.events_of("text").len();

    cancel_a_paste_at_its_key(live.input(), &fixture, "NEW čćž").await;
    let seen = fixture.events_of("clipboard").len();
    live.close().await;
    let pasted = fixture
        .wait_event("the late paste", "text", marker, |e| e["widget"] == "entry")
        .await;
    assert_eq!(pasted["text"], "xNEW čćž");

    fixture
        .wait_event("Mutter takes the clipboard over", "clipboard", seen, |e| {
            formats_of(e).contains(&"text/plain;charset=utf-8".to_owned())
        })
        .await;
    assert_eq!(
        clipboard_of(&h).await,
        Saved::Text("OLD".to_owned()),
        "the text of the user is on the clipboard after the live desktop closed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_picture_on_the_clipboard_survives_the_end_of_a_live_desktop_after_a_paste() {
    let h = harness().await;
    let live = h.open_live().await;
    let fixture = Fixture::launch_with(&live, &[("GDM_FIXTURE_COPY_IMAGE", "1")]).await;
    let _cleanup = KillOnDrop(fixture.pid);
    let input = live.input();
    let (x, y) = fixture.center("entry");
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    input.press_key("F9").await.unwrap();
    fixture
        .wait_event("the picture is on the clipboard", "copied", 0, |e| {
            e["local"] == true && formats_of(e).contains(&"image/png".to_owned())
        })
        .await;
    // What the application offers, read by a program that is not part of this live desktop.
    // The picture is read while the live desktop is open, through a session of the harness.
    let session = h.shell.input().session();
    let mut reader = Clipboard::enable(session).await.unwrap();
    let before = reader.save(session, Policy::Keep).await.unwrap();
    let Saved::Formats(before) = before else {
        panic!("a picture is not text: {before:?}");
    };
    let picture = before
        .iter()
        .find(|f| f.mime == "image/png")
        .expect("the picture")
        .clone();
    assert!(picture.data.starts_with(b"\x89PNG"));
    drop(reader);

    input.type_text("pasted text", paste()).await.unwrap();
    // Close at once: the copy that Mutter keeps must be complete by now.
    let seen = fixture.events_of("clipboard").len();
    live.close().await;
    fixture.wait_text("entry", "pasted text").await;

    fixture
        .wait_event("Mutter takes the clipboard over", "clipboard", seen, |e| {
            formats_of(e).contains(&"image/png".to_owned())
        })
        .await;
    let Saved::Formats(after) = clipboard_of(&h).await else {
        panic!("the picture is gone after the live desktop closed");
    };
    // Mutter keeps one format, and it is the picture, byte for byte.
    assert_eq!(
        after.len(),
        1,
        "{:?}",
        after.iter().map(|f| &f.mime).collect::<Vec<_>>()
    );
    assert_eq!(after[0].mime, "image/png");
    assert_eq!(after[0].data, picture.data);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_text_of_a_rich_clipboard_survives_the_end_of_a_live_desktop() {
    let h = harness().await;
    let live = h.open_live().await;
    let fixture = Fixture::launch_with(&live, &[("GDM_FIXTURE_COPY_HTML", "1")]).await;
    let _cleanup = KillOnDrop(fixture.pid);
    let input = live.input();
    let (x, y) = fixture.center("entry");
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    input.press_key("F8").await.unwrap();
    fixture
        .wait_event("text and HTML are on the clipboard", "copied", 0, |e| {
            e["local"] == true && formats_of(e).contains(&"text/html".to_owned())
        })
        .await;

    input.type_text("pasted text", paste()).await.unwrap();
    // While the live desktop is open, everything is back, in every format.
    let session = h.shell.input().session();
    let mut reader = Clipboard::enable(session).await.unwrap();
    let Saved::Formats(open) = reader.save(session, Policy::Keep).await.unwrap() else {
        panic!("text and HTML are more than text");
    };
    drop(reader);
    let mut open: Vec<_> = open.into_iter().map(|f| (f.mime, f.data)).collect();
    open.sort();
    assert_eq!(
        open,
        [
            ("text/html".to_owned(), b"<b>rich</b>".to_vec()),
            ("text/plain;charset=utf-8".to_owned(), b"rich".to_vec()),
        ]
    );

    live.close().await;
    // After it, only the text is left: Mutter keeps one format.
    assert_eq!(clipboard_of(&h).await, Saved::Text("rich".to_owned()));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_clipboard_is_empty_after_a_paste_and_after_the_live_desktop_closes() {
    let h = harness().await;
    assert_eq!(
        clipboard_of(&h).await,
        Saved::Nothing,
        "the Shell starts with nothing"
    );
    let live = h.open_live().await;
    let fixture = Fixture::launch(&live).await;
    let _cleanup = KillOnDrop(fixture.pid);
    let (x, y) = fixture.center("entry");
    let input = live.input();
    input.click(x, y, Button::Left, 1, &[]).await.unwrap();
    let seen = fixture.events_of("clipboard").len();

    input.type_text("a secret", paste()).await.unwrap();
    fixture.wait_text("entry", "a secret").await;
    // The last thing the application sees is an empty clipboard, not the pasted text.
    fixture
        .wait_event("the clipboard is empty again", "clipboard", seen, |e| {
            formats_of(e).is_empty()
        })
        .await;
    let events = fixture.events_of("clipboard");
    assert!(formats_of(events.last().unwrap()).is_empty(), "{events:?}");
    let seen = events.len();

    live.close().await;
    // Give Mutter the time that it would need to take over (it does so at once).
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        fixture.events_of("clipboard").len(),
        seen,
        "nothing took the clipboard"
    );
    assert_eq!(clipboard_of(&h).await, Saved::Nothing);
}

fn formats_of(event: &serde_json::Value) -> Vec<String> {
    event["formats"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|f| f.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_one_live_desktop_is_open_per_session() {
    let h = harness().await;
    let first = h.open_live().await;
    let e = Desktop::open_live(h.target()).await.err().unwrap();
    assert_eq!(e.code(), "live_already_open");
    first.close().await;
    // The slot is free again.
    h.open_live().await.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_shell_ending_the_session_ends_the_desktop_and_it_does_not_reconnect() {
    let h = harness_with_closer().await;
    let registry = h.registry();
    let opened = registry.open_live(&CancellationToken::new()).await.unwrap();
    assert!(opened.live);
    let seen = h.sessions_seen().await;
    assert!(seen >= 1, "the Shell tracked the remote session");

    let lease = registry.lease(&opened.id).await.unwrap();
    lease.run(async { lease.status().await }).await.unwrap();

    // The stop button of the top bar.
    assert!(h.stop_sessions().await >= 1);
    tokio::time::timeout(WAIT, lease.wait_closed())
        .await
        .expect("the desktop notices the end of the session");

    for _ in 0..3 {
        let e = lease.run(async { lease.status().await }).await.unwrap_err();
        assert_eq!(e.code(), "desktop_closed");
        assert!(e.to_string().contains("stop button"), "{e}");
    }
    let e = lease
        .run(async { lease.pointer_info().await })
        .await
        .unwrap_err();
    assert_eq!(e.code(), "desktop_closed");
    assert_eq!(h.sessions_seen().await, seen, "no new session was started");

    // The user's desktop is untouched, and the id can still be closed.
    assert!(h.shell_answers().await);
    drop(lease);
    registry.close(&opened.id).await.unwrap();
    assert!(
        registry.lease(&opened.id).await.is_err(),
        "closed ids are gone"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_call_that_runs_when_the_session_ends_stops_at_once() {
    let h = harness_with_closer().await;
    let registry = h.registry();
    let opened = registry.open_live(&CancellationToken::new()).await.unwrap();
    let lease = registry.lease(&opened.id).await.unwrap();
    let started = std::time::Instant::now();
    let (waiting, _) = tokio::join!(
        lease.run(async {
            tokio::time::sleep(Duration::from_secs(600)).await;
            Ok(())
        }),
        async {
            assert!(h.stop_sessions().await >= 1);
        }
    );
    assert_eq!(waiting.unwrap_err().code(), "desktop_closed");
    assert!(started.elapsed() < Duration::from_secs(60));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recipe_on_a_live_desktop_ends_with_desktop_closed_when_the_session_ends() {
    let h = harness_with_closer().await;
    let registry = std::sync::Arc::new(h.registry());
    let server = Server::new(registry.clone());
    let out = tempfile::tempdir().unwrap();
    let call = |tool: &str, args: serde_json::Value| {
        let server = &server;
        let tool = tool.to_owned();
        async move {
            server
                .run_tool(
                    &tool,
                    args.as_object().unwrap().clone(),
                    CancellationToken::new(),
                )
                .await
        }
    };
    let recipe =
        "version: 1\nname: live-recipe\ndesktop: { mode: live }\nsteps:\n  - sleep: 600s\n";
    let started = call(
        "recipe_run",
        json!({"recipe": recipe, "output_dir": out.path().join("run").display().to_string()}),
    )
    .await
    .unwrap();
    let run_id = started.structured["run_id"].as_str().unwrap().to_owned();
    // The run opens the live desktop; wait for that, then end the session.
    wait_for("the recipe opens the live desktop", || async {
        h.sessions_seen().await >= 1
    })
    .await;
    assert!(h.stop_sessions().await >= 1);
    let status = loop {
        let status = call("recipe_status", json!({"run_id": run_id, "wait": 5}))
            .await
            .unwrap();
        if status.structured["status"] != "running" && status.structured["status"] != "starting" {
            break status;
        }
    };
    assert_eq!(
        status.structured["status"], "error",
        "{}",
        status.structured
    );
    let text = status.structured.to_string();
    assert!(text.contains("desktop_closed"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_locked_screen_gives_desktop_locked_when_opening_and_never_a_half_open_desktop() {
    let h = harness_with_closer().await;
    // What the lock screen does to remote access in the Shell itself.
    h.inhibit_remote_access().await;
    let e = Desktop::open_live(h.target()).await.err().unwrap();
    assert_eq!(e.code(), "desktop_locked", "{e}");
    assert!(e.to_string().contains("locked"), "{e}");
    // Nothing is left half-open: the one-per-session slot is free, and the Shell is fine.
    assert!(h.shell_answers().await);
    h.allow_remote_access().await;
    h.open_live().await.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_that_the_lock_screen_closes_is_reported_as_ended() {
    let h = harness_with_closer().await;
    let registry = h.registry();
    let opened = registry.open_live(&CancellationToken::new()).await.unwrap();
    h.inhibit_remote_access().await;
    let lease = registry.lease(&opened.id).await.unwrap();
    tokio::time::timeout(WAIT, lease.wait_closed())
        .await
        .unwrap();
    let e = lease.run(async { lease.status().await }).await.unwrap_err();
    // The Shell says the screen is not locked (its answer comes later than the closing);
    // the code is the same in both cases.
    assert_eq!(e.code(), "desktop_closed", "{e}");
    drop(lease);
    h.allow_remote_access().await;
    registry.close(&opened.id).await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shell_without_the_helper_extension_is_refused_with_the_command_to_run() {
    let h = harness().await;
    let conn = h.bus().await;
    let reply = conn
        .call_method(
            Some("org.gnome.Shell"),
            "/org/gnome/Shell",
            Some("org.gnome.Shell.Extensions"),
            "DisableExtension",
            &(shell::EXTENSION_UUID,),
        )
        .await
        .unwrap();
    assert!(reply.body().deserialize::<bool>().unwrap());
    wait_for("the helper leaves the bus", || async {
        !shell::extension_running(&conn).await.unwrap()
    })
    .await;
    let e = Desktop::open_live(h.target())
        .await
        .err()
        .expect("opening fails");
    assert_eq!(e.code(), "startup_failed", "{e}");
    assert!(e.to_string().contains("extension install"), "{e}");
    // Nothing stayed open: with the helper back, opening works.
    let reply = conn
        .call_method(
            Some("org.gnome.Shell"),
            "/org/gnome/Shell",
            Some("org.gnome.Shell.Extensions"),
            "EnableExtension",
            &(shell::EXTENSION_UUID,),
        )
        .await
        .unwrap();
    assert!(reply.body().deserialize::<bool>().unwrap());
    wait_for("the helper is back", || async {
        shell::extension_running(&conn).await.unwrap()
    })
    .await;
    h.open_live().await.close().await;
}

/// Polls an async condition, with the usual timeout. No fixed sleep stands in for it.
async fn wait_for<F, Fut>(what: &str, mut check: F)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let deadline = std::time::Instant::now() + WAIT;
    while !check().await {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_overview_is_hidden_only_when_it_is_showing() {
    let h = harness().await;
    let conn = h.bus().await;
    assert!(!shell::overview_active(&conn).await.unwrap());
    // Super opens the overview.
    h.shell.input().press_key("super").await.unwrap();
    wait_for("the overview shows", || async {
        shell::overview_active(&conn).await.unwrap()
    })
    .await;
    let live = h.open_live().await;
    assert!(
        !shell::overview_active(&conn).await.unwrap(),
        "it was hidden"
    );
    live.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_tool_opens_a_live_desktop_only_when_the_server_allows_it() {
    let h = harness().await;
    let call = |registry: Registry, args: serde_json::Value| async move {
        Server::new(std::sync::Arc::new(registry))
            .run_tool(
                "desktop_open",
                args.as_object().unwrap().clone(),
                CancellationToken::new(),
            )
            .await
    };
    // Without the flag.
    let e = call(Registry::new(), json!({"mode": "live"}))
        .await
        .err()
        .unwrap();
    assert_eq!(e.code(), "live_not_allowed");
    // With it, and with arguments that a live desktop cannot take.
    let allowed = || Registry::new().with_live(LivePolicy::Fixed(h.target()));
    let e = call(allowed(), json!({"mode": "live", "scale": 2}))
        .await
        .err()
        .unwrap();
    assert_eq!(e.code(), "invalid_argument");
    // Accepted.
    let registry = std::sync::Arc::new(allowed());
    let server = Server::new(registry.clone());
    let out = server
        .run_tool(
            "desktop_open",
            json!({"mode": "live"}).as_object().unwrap().clone(),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(out.structured["mode"], "live");
    assert!(out.structured["desktop_id"].is_string());
    registry.close_all().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn elements_need_accessibility_and_it_is_never_turned_on() {
    let h = harness().await;
    // Accessibility is off in this session. It is switched off on the private bus of the
    // harness, which is the session of the test.
    let conn = h.bus().await;
    conn.call_method(
        Some("org.a11y.Bus"),
        "/org/a11y/bus",
        Some("org.freedesktop.DBus.Properties"),
        "Set",
        &("org.a11y.Status", "IsEnabled", zbus::Variant::from(false)),
    )
    .await
    .unwrap();
    assert!(!shell::accessibility_enabled(&conn).await.unwrap());

    let registry = h.registry();
    let opened = registry.open_live(&CancellationToken::new()).await.unwrap();
    assert!(
        opened
            .warnings
            .iter()
            .any(|w| w.contains("Accessibility is off")),
        "{:?}",
        opened.warnings
    );
    let lease = registry.lease(&opened.id).await.unwrap();
    let query = gnome_desktop_mcp::ui::Query::default();
    let e = lease
        .run(async { lease.ui_find(&query, &Default::default()).await.map(drop) })
        .await
        .unwrap_err();
    assert_eq!(e.code(), "accessibility_off");
    // Screenshots and input work.
    lease
        .run(async {
            lease
                .screenshot(ScreenshotOptions::default())
                .await
                .map(drop)
        })
        .await
        .unwrap();
    lease
        .run(async { lease.input().move_pointer(5.0, 5.0, None).await.map(drop) })
        .await
        .unwrap();
    // The server did not switch it on.
    assert!(!shell::accessibility_enabled(&conn).await.unwrap());
    drop(lease);
    registry.close_all().await;
}
