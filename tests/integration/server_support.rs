//! What the MCP server builds on: waiting, launching by app id, the status of a desktop,
//! recordings that end by themselves, and desktops that die or are cancelled half-open.

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use gnome_desktop_mcp::capture::record::{
    RecordOptions, RecordingInfo, RecordingState, StopReason,
};
use gnome_desktop_mcp::desktop::{AppState, AppTarget, Condition, Desktop, Registry};
use rustix::process::{Pid, Signal, kill_process};

use crate::support::{Fixture, WAIT, eventually, open, options};

fn fixture_command() -> Vec<String> {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/app.py");
    vec!["/usr/bin/python3".to_owned(), script.display().to_string()]
}

fn record_to(path: &Path, max_duration: Duration) -> RecordOptions {
    RecordOptions {
        path: Some(path.to_owned()),
        max_duration,
        ..Default::default()
    }
}

/// Waits until the recording has ended by itself, and returns how it is listed.
async fn wait_ended(desktop: &Desktop, id: &str) -> RecordingInfo {
    let deadline = Instant::now() + WAIT;
    loop {
        let listed = desktop.recordings().await;
        if let Some(info) = listed
            .into_iter()
            .find(|r| r.id == id && matches!(r.state, RecordingState::Ended { .. }))
        {
            return info;
        }
        assert!(Instant::now() < deadline, "recording {id} never ended");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn status_shows_monitors_windows_pointer_and_recordings() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("status.webm");
    let started = desktop
        .record_start(record_to(&file, Duration::from_secs(60)))
        .await
        .unwrap();
    desktop
        .input()
        .move_pointer(30.0, 40.0, None)
        .await
        .unwrap();

    let status = desktop.status().await.unwrap();
    assert_eq!(status.monitors.len(), 1);
    assert!(status.windows.iter().any(|w| w.id == fixture.window.id));
    assert_eq!(status.pointer, (30, 40));
    assert_eq!(status.recordings.len(), 1);
    assert_eq!(status.recordings[0].id, started.id);
    assert_eq!(status.recordings[0].path, file);
    assert_eq!(status.recordings[0].state, RecordingState::Running);

    let info = desktop.pointer_info().await.unwrap();
    assert_eq!((info.x, info.y), (30, 40));
    desktop.record_stop(&started.id, 1).await.unwrap();
    assert!(desktop.recordings().await.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recording_that_ended_by_itself_stays_listed_until_it_is_collected() {
    let desktop = open(options()).await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("short.webm");
    let started = desktop
        .record_start(record_to(&file, Duration::from_secs(1)))
        .await
        .unwrap();

    let ended = wait_ended(&desktop, &started.id).await;
    let RecordingState::Ended { reason, frames, .. } = ended.state else {
        unreachable!()
    };
    assert_eq!(reason, StopReason::MaxDuration);
    assert!(frames > 0);
    assert!(file.exists(), "the file stays");

    let recording = desktop.record_stop(&started.id, 2).await.unwrap();
    assert_eq!(recording.reason, StopReason::MaxDuration);
    assert_eq!(recording.path, file);
    assert!(desktop.recordings().await.is_empty());
    let again = desktop.record_stop(&started.id, 1).await.unwrap_err();
    assert_eq!(again.code(), "unknown_recording");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_reports_the_files_of_recordings_nobody_collected() {
    let desktop = open(options()).await;
    let dir = tempfile::tempdir().unwrap();
    let first = dir.path().join("first.webm");
    let second = dir.path().join("second.webm");

    let a = desktop
        .record_start(record_to(&first, Duration::from_secs(1)))
        .await
        .unwrap();
    wait_ended(&desktop, &a.id).await;
    let b = desktop
        .record_start(record_to(&second, Duration::from_secs(60)))
        .await
        .unwrap();

    let footprint = crate::support::Footprint::of(&desktop);
    let report = desktop.detach_close().await;
    footprint.assert_clean();

    let mut files: Vec<_> = report
        .recordings
        .iter()
        .map(|r| (r.id.clone(), r.path.clone()))
        .collect();
    files.sort();
    let mut expected = vec![(a.id, first.clone()), (b.id, second.clone())];
    expected.sort();
    assert_eq!(files, expected);
    for file in [first, second] {
        assert!(std::fs::metadata(&file).unwrap().len() > 0, "{file:?}");
    }
    let reasons: Vec<_> = report
        .recordings
        .iter()
        .filter_map(|r| match &r.state {
            RecordingState::Ended { reason, .. } => Some(reason.clone()),
            RecordingState::Running => None,
        })
        .collect();
    assert_eq!(reasons.len(), 2, "no recording is left running");
    assert!(reasons.contains(&StopReason::MaxDuration));
    // Closing finishes a running recording the way a stop does.
    assert!(reasons.contains(&StopReason::Requested), "{reasons:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_for_a_window_sees_one_that_opens_later_and_times_out_otherwise() {
    let desktop = open(options()).await;

    // The app opens its window a moment after it starts.
    let mut command = vec![
        "sh".to_owned(),
        "-c".to_owned(),
        "sleep 1; exec \"$@\"".to_owned(),
        "sh".to_owned(),
    ];
    command.extend(fixture_command());
    let log = desktop.log_dir().join("fixture.jsonl");
    let env = vec![("GDM_FIXTURE_LOG".to_owned(), log.display().to_string())];
    desktop.launch(&command, None, &env).unwrap();

    let found = desktop
        .wait_for(
            &Condition::Window {
                title: Some("gdm fixt".into()),
                app_id: None,
            },
            Duration::from_secs(20),
        )
        .await
        .unwrap();
    assert!(found.matched);
    assert_eq!(found.window.unwrap().title, "GDM Fixture");
    assert!(
        found.elapsed >= Duration::from_millis(500),
        "{:?}",
        found.elapsed
    );

    let started = Instant::now();
    let missed = desktop
        .wait_for(
            &Condition::Window {
                title: Some("no such window".into()),
                app_id: None,
            },
            Duration::from_secs(1),
        )
        .await
        .unwrap();
    assert!(!missed.matched, "a timeout is a result, not an error");
    assert!(started.elapsed() >= Duration::from_secs(1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn waiting_for_stillness_matches_on_a_quiet_screen_and_not_on_an_animation() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let still = Condition::Still {
        monitor: None,
        quiet: Duration::from_millis(500),
    };

    let quiet = desktop
        .wait_for(&still, Duration::from_secs(15))
        .await
        .unwrap();
    assert!(quiet.matched, "an idle desktop is still");

    // The fixture animates a picture while its toggle is on.
    let (x, y) = fixture.center("animate-toggle");
    desktop
        .input()
        .click(x, y, Default::default(), 1, &[])
        .await
        .unwrap();
    fixture
        .wait_event("the animation starts", "animation", 0, |e| {
            e["active"] == true
        })
        .await;
    let moving = desktop
        .wait_for(&still, Duration::from_secs(2))
        .await
        .unwrap();
    assert!(!moving.matched, "an animation is not still");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_starts_by_command_and_reports_its_window() {
    let desktop = open(options()).await;
    let log = desktop.log_dir().join("fixture.jsonl");
    let env = vec![("GDM_FIXTURE_LOG".to_owned(), log.display().to_string())];

    let launched = desktop
        .launch_app(&AppTarget::Command(fixture_command()), None, &env)
        .await
        .unwrap();
    let window = launched.window.expect("the fixture opens a window");
    assert_eq!(window.title, "GDM Fixture");
    assert_eq!(window.pid, i32::try_from(launched.pid).unwrap());
    assert_eq!(launched.state, AppState::Running);

    // A program that ends at once gives no window, and the exit is reported.
    let failed = desktop
        .launch_app(
            &AppTarget::Command(vec!["sh".into(), "-c".into(), "exit 3".into()]),
            None,
            &[],
        )
        .await
        .unwrap();
    assert!(failed.window.is_none());
    assert_eq!(failed.state, AppState::Exited { code: Some(3) });

    let missing = desktop
        .launch_app(
            &AppTarget::Command(vec!["/no/such/program".into()]),
            None,
            &[],
        )
        .await
        .unwrap_err();
    assert_eq!(missing.code(), "launch_failed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_starts_by_desktop_file_id() {
    let desktop = open(options()).await;

    let launched = desktop
        .launch_app(&AppTarget::Id("org.gnome.TextEditor".into()), None, &[])
        .await
        .unwrap();
    let window = launched
        .window
        .unwrap_or_else(|| panic!("no window; log: {:?}", launched.log));
    assert_eq!(window.app_id, "org.gnome.TextEditor");

    let unknown = desktop
        .launch_app(&AppTarget::Id("org.example.NoSuchApp".into()), None, &[])
        .await
        .unwrap_err();
    assert_eq!(unknown.code(), "app_not_found");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn apps_cannot_be_pointed_at_the_users_session_through_the_environment() {
    let desktop = open(options()).await;
    for name in [
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "WAYLAND_DISPLAY",
        "HOME",
    ] {
        let error = desktop
            .launch_app(
                &AppTarget::Command(vec!["true".into()]),
                None,
                &[(name.to_owned(), "/elsewhere".to_owned())],
            )
            .await
            .unwrap_err();
        assert_eq!(error.code(), "invalid_argument", "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_desktop_whose_shell_died_reports_it_and_can_still_be_closed() {
    let registry = Registry::new();
    let (desktop, _slot) = open(options()).await.detach();
    let footprint = crate::support::Footprint::of(&desktop);
    let pid = desktop.shell_pid().expect("the shell runs");
    let id = registry.insert(desktop).unwrap();

    // The pid is the one this process started for this desktop.
    kill_process(
        Pid::from_raw(i32::try_from(pid).unwrap()).unwrap(),
        Signal::KILL,
    )
    .unwrap();

    let lease = registry.lease(&id).await.unwrap();
    tokio::time::timeout(WAIT, lease.wait_closed())
        .await
        .expect("the desktop notices that its Shell is gone");
    let error = lease.run(lease.status()).await.unwrap_err();
    assert_eq!(error.code(), "desktop_closed");
    let error = lease
        .run(lease.input().click(10.0, 10.0, Default::default(), 1, &[]))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "desktop_closed");
    drop(lease);

    assert_eq!(registry.ids(), std::slice::from_ref(&id));
    registry.close(&id).await.unwrap();
    assert!(registry.ids().is_empty(), "the slot is free");
    footprint.assert_clean();
    assert_eq!(
        registry.lease(&id).await.err().unwrap().code(),
        "unknown_desktop"
    );
}

/// Run by `a_desktop_that_is_cancelled_while_it_opens_leaves_nothing_behind` in a child
/// process with its own runtime and temp directories. `GDM_HELPER_DELAY_MS` says when the
/// open call is given up.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "helper of another test"]
async fn helper_open_then_give_up() {
    let delay: u64 = std::env::var("GDM_HELPER_DELAY_MS")
        .expect("started by the other test")
        .parse()
        .unwrap();
    let registry = Registry::new();
    let cancel = tokio_util::sync::CancellationToken::new();
    let open = registry.open(options(), &cancel);
    let outcome = tokio::select! {
        result = open => Some(result),
        () = tokio::time::sleep(Duration::from_millis(delay)) => None,
    };
    cancel.cancel();
    match outcome {
        // The open call was dropped by the select above.
        None => println!("outcome=dropped"),
        Some(Ok(opened)) => {
            println!("outcome=opened");
            registry.close(&opened.id).await.unwrap();
        }
        Some(Err(e)) => println!("outcome=error {}", e.code()),
    }
    assert!(registry.ids().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_desktop_that_is_cancelled_while_it_opens_leaves_nothing_behind() {
    let pipewire =
        std::path::PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join("pipewire-0");
    // Different delays hit different phases of the start.
    for delay in [20, 400, 1200, 2500] {
        let runtime = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(&pipewire, runtime.path().join("pipewire-0")).unwrap();

        let output = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "server_support::helper_open_then_give_up",
                "--ignored",
                "--nocapture",
            ])
            .env("XDG_RUNTIME_DIR", runtime.path())
            .env("TMPDIR", temp.path())
            .env("GDM_HELPER_DELAY_MS", delay.to_string())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success(),
            "delay {delay}: {text}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );

        let left = |dir: &Path| -> Vec<String> {
            std::fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n != "pipewire-0")
                .collect()
        };
        // The cleanup of a dropped start may run in a helper process; give it time.
        eventually(
            &format!("nothing is left after a cancel at {delay} ms ({text})"),
            WAIT,
            || (left(runtime.path()).is_empty() && left(temp.path()).is_empty()).then_some(()),
        )
        .await;
    }
}
