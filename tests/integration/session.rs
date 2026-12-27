//! Starting, stopping and dying: nothing may be left behind, and nothing of the
//! developer's session may be touched.

use std::process::{Command, Stdio};
use std::time::Duration;

use zbus::fdo::DBusProxy;
use zbus::names::{BusName, WellKnownName};

use crate::support::{Fixture, WAIT, eventually, open, options};

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_desktop_exposes_monitors_windows_and_logs() {
    let desktop = open(options()).await;

    let monitors = desktop.monitors();
    assert_eq!(monitors.len(), 1);
    assert_eq!(
        (monitors[0].monitor.width, monitors[0].monitor.height),
        (1280, 800)
    );
    assert!(monitors[0].node_id > 0);
    assert!(desktop.log_dir().join("shell.log").exists());
    assert!(!desktop.is_closed());
    assert!(
        desktop.shell().wait_frame().await.unwrap(),
        "no frame was painted"
    );

    let fixture = Fixture::launch(&desktop).await;
    let windows = desktop.windows().await.unwrap();
    assert!(windows.iter().any(|w| w.id == fixture.window.id));
    assert!(
        desktop
            .shell()
            .activate_window(fixture.window.id)
            .await
            .unwrap()
    );
    assert!(!desktop.shell().activate_window(u64::MAX).await.unwrap());
    assert_eq!(desktop.shell().input_source().await.unwrap(), "us");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn twenty_open_close_rounds_leave_nothing_behind() {
    for round in 0..20 {
        let desktop = open(options()).await;
        // Half of the rounds run an app, which is also a process that must go away.
        if round % 2 == 0 {
            Fixture::launch(&desktop).await;
        }
        let footprint = if round % 4 == 1 {
            desktop.drop_now()
        } else {
            desktop.close().await
        };
        footprint.assert_clean();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_app_in_its_own_session_does_not_block_closing() {
    let desktop = open(options()).await;
    // `setsid` leaves the process group of the desktop, so stopping the group misses it.
    // The shell prints once it has done so.
    let command = ["setsid", "sh", "-c", "echo started; sleep 1000"].map(String::from);
    let app = desktop.launch(&command, None, &[]).unwrap();
    eventually("the app started", WAIT, || {
        std::fs::read_to_string(&app.log)
            .ok()?
            .contains("started")
            .then_some(())
    })
    .await;

    tokio::time::timeout(Duration::from_secs(30), desktop.close())
        .await
        .expect("closing must not wait for the app")
        .assert_clean();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_startup_cleans_up_after_itself() {
    // The child process has a runtime dir without a PipeWire socket, so startup fails
    // after the directories and the cleanup helper exist.
    let runtime = tempfile::tempdir().unwrap();
    let temp = tempfile::tempdir().unwrap();

    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "session::helper_open_with_missing_pipewire",
            "--ignored",
            "--nocapture",
        ])
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("TMPDIR", temp.path())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("code=startup_failed"), "{text}");
    assert_eq!(
        std::fs::read_dir(runtime.path()).unwrap().count(),
        0,
        "runtime dir is empty"
    );
    assert_eq!(
        std::fs::read_dir(temp.path()).unwrap().count(),
        0,
        "temp dir is empty"
    );
}

/// Run by `a_failed_startup_cleans_up_after_itself` in a child process with a runtime dir
/// that has no PipeWire socket. Ignored so that a normal run skips it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "helper of another test"]
async fn helper_open_with_missing_pipewire() {
    let result = gnome_desktop_mcp::desktop::Desktop::open_isolated(options()).await;
    let error = result.err().expect("there is no PipeWire socket");
    println!("code={}", error.code());
}

/// Run by `killing_the_owner_leaves_nothing_behind` in a child process that gets killed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "helper of another test"]
async fn helper_open_and_wait_to_be_killed() {
    let report = std::env::var("GDM_HELPER_REPORT").expect("started by the other test");
    let desktop = open(options()).await;
    Fixture::launch(&desktop).await;
    let text = format!(
        "{}\n{}\n",
        desktop.runtime_dir().display(),
        desktop.base_dir().display()
    );
    std::fs::write(format!("{report}.tmp"), text).unwrap();
    std::fs::rename(format!("{report}.tmp"), &report).unwrap();
    tokio::time::sleep(Duration::from_secs(600)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn killing_the_owner_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let report = dir.path().join("report");
    let mut helper = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "session::helper_open_and_wait_to_be_killed",
            "--ignored",
            "--nocapture",
        ])
        .env("GDM_HELPER_REPORT", &report)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let text = eventually(
        "the helper opened a desktop",
        Duration::from_secs(60),
        || std::fs::read_to_string(&report).ok(),
    )
    .await;
    let mut lines = text.lines();
    let footprint = crate::support::Footprint {
        runtime: lines.next().unwrap().into(),
        base: lines.next().unwrap().into(),
    };
    assert!(
        !footprint.leftovers().is_empty(),
        "the desktop is running before the kill"
    );

    helper.kill().unwrap(); // SIGKILL: no destructor runs
    helper.wait().unwrap();

    footprint.wait_clean(WAIT);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn keyring_online_accounts_and_calendar_never_appear_on_the_private_bus() {
    let desktop = open(options()).await;
    // An application on the desktop is what would trigger portal and keyring activation.
    Fixture::launch(&desktop).await;

    let conn = zbus::connection::Builder::address(desktop.bus_address().as_str())
        .build()
        .await
        .unwrap();
    let dbus = DBusProxy::new(&conn).await.unwrap();
    // The Shell itself shows the keyring prompts, so it owns these two names. The keyring
    // daemon is not allowed to appear, and neither are online accounts or calendars.
    let banned = [
        "org.freedesktop.secrets",
        "org.gnome.keyring",
        "org.freedesktop.impl.portal.Secret",
        "org.gnome.OnlineAccounts",
        "org.gnome.evolution",
        "org.gnome.Shell.CalendarServer",
        "org.gnome.Calendar",
    ];
    let shell_prompters = [
        "org.gnome.keyring.SystemPrompter",
        "org.gnome.keyring.PrivatePrompter",
    ];
    let is_banned =
        |name: &str| banned.iter().any(|b| name.starts_with(b)) && !shell_prompters.contains(&name);

    let running: Vec<String> = dbus
        .list_names()
        .await
        .unwrap()
        .iter()
        .map(|n| n.to_string())
        .collect();
    let activatable: Vec<String> = dbus
        .list_activatable_names()
        .await
        .unwrap()
        .iter()
        .map(|n| n.to_string())
        .collect();
    assert!(
        running
            .iter()
            .any(|n| n == "dev.dusansimic.GnomeDesktopMcp"),
        "wrong bus: {running:?}"
    );
    assert!(
        activatable
            .iter()
            .any(|n| n == "org.freedesktop.portal.Desktop")
    );
    assert!(
        !running.iter().any(|n| is_banned(n)),
        "running: {running:?}"
    );
    for prompter in shell_prompters {
        let Ok(owner) = dbus
            .get_name_owner(BusName::try_from(prompter).unwrap())
            .await
        else {
            continue;
        };
        let pid = dbus
            .get_connection_unix_process_id(owner.into())
            .await
            .unwrap();
        assert_eq!(
            Some(pid),
            desktop.shell_pid(),
            "{prompter} must belong to the Shell"
        );
    }
    assert!(
        !activatable.iter().any(|n| is_banned(n)),
        "activatable: {activatable:?}"
    );

    // Asking for them must fail instead of starting them.
    for name in ["org.freedesktop.secrets", "org.gnome.OnlineAccounts"] {
        let result = dbus
            .start_service_by_name(WellKnownName::try_from(name).unwrap(), 0)
            .await;
        assert!(result.is_err(), "{name} could be started");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closed_is_detected_when_the_shell_dies() {
    let desktop = open(options()).await;
    let pid = desktop.shell_pid().expect("the shell is ours");
    assert!(!desktop.is_closed());

    rustix::process::kill_process(
        rustix::process::Pid::from_raw(pid as i32).unwrap(),
        rustix::process::Signal::KILL,
    )
    .unwrap();

    tokio::time::timeout(Duration::from_secs(10), desktop.wait_closed())
        .await
        .expect("the session was reported closed");
    assert!(desktop.is_closed());
    let e = desktop
        .input()
        .move_pointer(10.0, 10.0, None)
        .await
        .unwrap_err();
    assert_eq!(e.code(), "desktop_closed");

    desktop.close().await.assert_clean();
}
