//! Live mode through the binary. Every test starts a headless Shell of its own (the
//! "harness") and gives the server an environment built from scratch that points at that
//! Shell only: no variable of the test process is passed on. The environment goes through
//! `live_guard` first. The extension commands run with a private HOME.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Condvar, Mutex};
use std::time::Duration;

use gnome_desktop_mcp::desktop::{Desktop, DesktopOptions};
use serde_json::{Value, json};
use tempfile::tempdir;

use crate::client::{Flavor, Server, eventually};
use crate::fixture::Fixture;
use crate::live_guard;

const UUID: &str = "gnome-desktop-mcp@dusansimic.dev";

/// A test process has at most four isolated desktops. Tests run side by side, so they
/// take turns.
struct Gate {
    open: Mutex<usize>,
    freed: Condvar,
}

static GATE: Gate = Gate {
    open: Mutex::new(0),
    freed: Condvar::new(),
};
const AT_ONCE: usize = 3;

/// A headless Shell that stands in for the desktop of a user.
pub struct LiveShell {
    runtime: tokio::runtime::Runtime,
    desktop: Option<Desktop>,
}

impl LiveShell {
    pub fn start() -> Self {
        let mut open = GATE.open.lock().unwrap();
        while *open >= AT_ONCE {
            open = GATE.freed.wait(open).unwrap();
        }
        *open += 1;
        drop(open);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let desktop = runtime
            .block_on(Desktop::open_isolated(DesktopOptions {
                env: vec![("LANG".into(), "C.UTF-8".into())],
                ..Default::default()
            }))
            .unwrap_or_else(|e| panic!("could not start the harness Shell: {e}"));
        let shell = Self {
            runtime,
            desktop: Some(desktop),
        };
        let env = shell.env();
        live_guard::assert_private(
            &shell.bus_address(),
            shell.desktop().runtime_dir(),
            env.get("WAYLAND_DISPLAY").map(String::as_str),
        );
        shell
    }

    fn desktop(&self) -> &Desktop {
        self.desktop.as_ref().unwrap()
    }

    pub fn bus_address(&self) -> String {
        self.desktop().bus_address()
    }

    /// The whole environment of a process that runs "in the session of the user".
    pub fn env(&self) -> BTreeMap<String, String> {
        let mut env = self.desktop().app_env();
        for key in ["PATH", "LANG"] {
            if let Ok(value) = std::env::var(key) {
                env.entry(key.to_owned()).or_insert(value);
            }
        }
        env
    }

    /// Sets up `command` with that environment and nothing else.
    pub fn configure(&self, command: &mut Command) {
        let env = self.env();
        live_guard::assert_private(
            env.get("DBUS_SESSION_BUS_ADDRESS").unwrap(),
            Path::new(env.get("XDG_RUNTIME_DIR").unwrap()),
            env.get("WAYLAND_DISPLAY").map(String::as_str),
        );
        command.env_clear().envs(&env);
    }

    /// A server in live mode (or without the permission for it).
    pub fn server(&self, allow_live: bool) -> Server {
        let args: &[&str] = if allow_live {
            &["serve", "--allow-live"]
        } else {
            &["serve"]
        };
        Server::start_configured(Flavor::Stateless, args, |command| self.configure(command))
    }

    /// Runs the binary with that environment and waits for it.
    pub fn run(&self, args: &[&str], dir: &Path) -> Output {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gnome-desktop-mcp"));
        command.args(args).current_dir(dir).stdin(Stdio::null());
        self.configure(&mut command);
        command.output().expect("run the binary")
    }

    /// The Shell still answers, so nothing ended it.
    pub fn answers(&self) -> bool {
        self.runtime.block_on(self.desktop().windows()).is_ok()
    }

    pub fn windows(&self) -> Vec<gnome_desktop_mcp::shell::Window> {
        self.runtime.block_on(self.desktop().windows()).unwrap()
    }

    /// Asks the Shell about the helper extension, on the private bus.
    pub fn extension_enabled(&self) -> bool {
        self.runtime.block_on(async {
            let conn = zbus::connection::Builder::address(self.bus_address().as_str())
                .build()
                .await
                .unwrap();
            let reply = conn
                .call_method(
                    Some("org.gnome.Shell"),
                    "/org/gnome/Shell",
                    Some("org.gnome.Shell.Extensions"),
                    "GetExtensionInfo",
                    &(UUID,),
                )
                .await
                .unwrap();
            let info: std::collections::HashMap<String, zbus::OwnedVariant> =
                reply.body().deserialize().unwrap();
            info.get("enabled")
                .and_then(|v| bool::try_from(v).ok())
                .unwrap_or(false)
        })
    }
}

impl Drop for LiveShell {
    fn drop(&mut self) {
        if let Some(desktop) = self.desktop.take() {
            self.runtime.block_on(desktop.close());
        }
        let mut open = GATE.open.lock().unwrap();
        *open -= 1;
        GATE.freed.notify_one();
    }
}

fn kill(pid: u64) {
    if let Some(pid) = rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()) {
        let _ = rustix::process::kill_process(pid, rustix::process::Signal::KILL);
    }
}

fn is_running(pid: u64) -> bool {
    fs::read_to_string(format!("/proc/{pid}/stat"))
        .ok()
        .and_then(|s| {
            s.rsplit_once(')')
                .map(|(_, a)| a.trim_start().starts_with('Z'))
        })
        == Some(false)
}

#[test]
fn live_mode_is_refused_without_the_flag_and_the_message_says_who_adds_it() {
    let shell = LiveShell::start();
    let mut server = shell.server(false);
    let refused = server.call("desktop_open", json!({"mode": "live"}));
    assert_eq!(refused.error_code(), "live_not_allowed", "{}", refused.raw);
    let hint = refused.structured["hint"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    assert!(hint.contains("--allow-live"), "{hint}");
    assert!(hint.to_lowercase().contains("only the user"), "{hint}");
    // The refusal changed nothing, and the Shell is as it was.
    assert!(shell.answers());
    assert!(shell.windows().is_empty());

    // A recipe cannot ask for it either, however it is given.
    let recipe = "version: 1\nname: t\ndesktop: { mode: live }\nsteps:\n  - sleep: 1s\n";
    let valid = server
        .call("recipe_validate", json!({"recipe": recipe}))
        .ok();
    assert_eq!(valid.structured["valid"], false, "{}", valid.raw);
    assert!(valid.structured.to_string().contains("--allow-live"));
    let run = server.call("recipe_run", json!({"recipe": recipe}));
    assert_eq!(run.error_code(), "invalid_recipe", "{}", run.raw);
}

#[test]
fn live_mode_works_with_the_flag_and_closing_leaves_the_session_alone() {
    let shell = LiveShell::start();
    let dir = tempdir().unwrap();
    let mut server = shell.server(true);

    // Arguments of a private desktop mean nothing here.
    let bad = server.call("desktop_open", json!({"mode": "live", "size": "800x600"}));
    assert_eq!(bad.error_code(), "invalid_argument", "{}", bad.raw);

    let opened = server.call("desktop_open", json!({"mode": "live"})).ok();
    assert_eq!(opened.structured["mode"], "live");
    let id = opened.structured["desktop_id"].as_str().unwrap().to_owned();
    assert!(!opened.structured["monitors"].as_array().unwrap().is_empty());

    // A second live desktop in the same session is refused.
    let second = server.call("desktop_open", json!({"mode": "live"}));
    assert_eq!(second.error_code(), "live_already_open");

    let log = dir.path().join("fixture.jsonl");
    let fixture = Fixture::launch(&mut server, &id, &log);
    let pid = server
        .call("desktop_status", json!({"desktop_id": id}))
        .ok()
        .structured["windows"][0]["pid"]
        .as_u64()
        .unwrap();
    let (x, y) = fixture.center("button");
    server
        .call("pointer_click", json!({"desktop_id": id, "x": x, "y": y}))
        .ok();
    fixture.wait_event("a click", "click", 0, |e| e["widget"] == "button");
    let shot = server.call("screenshot", json!({"desktop_id": id})).ok();
    assert_eq!(shot.images().len(), 1);

    let closed = server.call("desktop_close", json!({"desktop_id": id})).ok();
    assert_eq!(closed.structured["closed"], true);
    assert!(shell.answers());
    assert!(is_running(pid), "the application of the agent goes on");
    assert_eq!(shell.windows().len(), 1, "its window is still there");
    kill(pid);
}

#[test]
fn a_recipe_can_run_on_the_live_desktop_when_the_server_allows_it() {
    let shell = LiveShell::start();
    let dir = tempdir().unwrap();
    let mut server = shell.server(true);
    let recipe = "version: 1\nname: live-smoke\ndesktop: { mode: live }\nsteps:\n  - move: { x: 200, y: 200 }\n  - sleep: 200ms\n  - screenshot: { name: shot }\n";
    let valid = server
        .call("recipe_validate", json!({"recipe": recipe}))
        .ok();
    assert_eq!(valid.structured["valid"], true, "{}", valid.raw);
    let out = dir.path().join("run");
    let started = server
        .call(
            "recipe_run",
            json!({"recipe": recipe, "output_dir": out.display().to_string()}),
        )
        .ok();
    let run_id = started.structured["run_id"].as_str().unwrap().to_owned();
    let status = eventually("the recipe ends", Duration::from_secs(60), || {
        let s = server
            .call("recipe_status", json!({"run_id": run_id, "wait": 5}))
            .ok();
        (s.structured["status"] != "running").then_some(s)
    });
    assert_eq!(status.structured["status"], "passed", "{}", status.raw);
    let result: Value =
        serde_json::from_str(&fs::read_to_string(out.join("result.json")).unwrap()).unwrap();
    assert_eq!(result["status"], "passed", "{result:#}");
    // The run closed its live desktop, and left the session alone.
    assert!(shell.answers());
    let again = server.call("desktop_open", json!({"mode": "live"})).ok();
    assert_eq!(again.structured["mode"], "live");
}

#[test]
fn the_command_line_runs_live_recipes_only_with_its_own_flag() {
    let shell = LiveShell::start();
    let dir = tempdir().unwrap();
    let file = dir.path().join("live.yaml");
    fs::write(
        &file,
        "version: 1\nname: live-cli\ndesktop: { mode: live }\nsteps:\n  - move: { x: 150, y: 150 }\n",
    )
    .unwrap();
    let file = file.display().to_string();

    // Both commands refuse without --allow-live, and say what to add.
    let refused = shell.run(&["validate", &file], dir.path());
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    assert!(String::from_utf8_lossy(&refused.stderr).contains("--allow-live"));
    let out = dir.path().join("refused");
    let refused = shell.run(
        &["run", &file, "--out", &out.display().to_string()],
        dir.path(),
    );
    assert_eq!(refused.status.code(), Some(2), "{refused:?}");
    assert!(!out.exists(), "nothing was started");
    assert!(shell.windows().is_empty());

    let valid = shell.run(&["validate", &file, "--allow-live"], dir.path());
    assert_eq!(valid.status.code(), Some(0), "{valid:?}");
    let out = dir.path().join("ran");
    let ran = shell.run(
        &[
            "run",
            &file,
            "--allow-live",
            "--out",
            &out.display().to_string(),
        ],
        dir.path(),
    );
    assert_eq!(ran.status.code(), Some(0), "{ran:?}");
    let result: Value =
        serde_json::from_str(&fs::read_to_string(out.join("result.json")).unwrap()).unwrap();
    assert_eq!(result["status"], "passed");
    assert!(shell.answers());
}

// ---- gnome-desktop-mcp extension ----

/// The `extension` command with a private HOME, and a bus only if the test gives one.
fn extension(home: &Path, bus: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gnome-desktop-mcp"));
    command
        .arg("extension")
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", std::env::var("PATH").unwrap_or_default())
        .stdin(Stdio::null());
    if let Some(bus) = bus {
        // Not XDG_RUNTIME_DIR: a missing bus variable must not lead to the bus of a user.
        command.env("DBUS_SESSION_BUS_ADDRESS", bus);
    }
    command.output().expect("run the binary")
}

fn installed(home: &Path) -> PathBuf {
    home.join(".local/share/gnome-shell/extensions").join(UUID)
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

#[test]
fn extension_install_status_and_uninstall_work_in_a_private_home_without_a_session() {
    let home = tempdir().unwrap();
    let extensions = home.path().join(".local/share/gnome-shell/extensions");
    // Another extension, which must stay as it is.
    let other = extensions.join("other@example.org");
    fs::create_dir_all(&other).unwrap();
    fs::write(
        other.join("metadata.json"),
        r#"{"uuid":"other@example.org"}"#,
    )
    .unwrap();

    let status = extension(home.path(), None, &["status"]);
    assert!(status.status.success(), "{status:?}");
    assert!(text(&status).contains("installed: no"), "{}", text(&status));

    let first = extension(home.path(), None, &["install"]);
    assert!(first.status.success(), "{}", text(&first));
    let out = text(&first);
    assert!(out.contains("created the folder"), "{out}");
    assert!(out.to_lowercase().contains("log out"), "{out}");
    let dir = installed(home.path());
    assert!(dir.join("extension.js").is_file() && dir.join("metadata.json").is_file());
    let metadata = fs::read_to_string(dir.join("metadata.json")).unwrap();
    assert_eq!(metadata, include_str!("../../extension/metadata.json"));

    // A second install changes nothing.
    let before = fs::metadata(dir.join("extension.js"))
        .unwrap()
        .modified()
        .unwrap();
    let second = extension(home.path(), None, &["install"]);
    assert!(second.status.success(), "{}", text(&second));
    assert!(text(&second).contains("changes: none"), "{}", text(&second));
    assert_eq!(
        fs::metadata(dir.join("extension.js"))
            .unwrap()
            .modified()
            .unwrap(),
        before
    );

    let status = extension(home.path(), None, &["status", "--json"]);
    let json: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(json["installed"]["state"], "ours");
    assert_eq!(json["installed"]["current"], true);
    assert_eq!(json["uuid"], UUID);

    // An old version is updated.
    let old = metadata.replace("\"version\": 1", "\"version\": 0");
    assert_ne!(old, metadata);
    fs::write(dir.join("metadata.json"), old).unwrap();
    fs::write(dir.join("extension.js"), "// old").unwrap();
    let status = extension(home.path(), None, &["status"]);
    assert!(text(&status).contains("version 0"), "{}", text(&status));
    let update = extension(home.path(), None, &["install"]);
    assert!(update.status.success(), "{}", text(&update));
    assert!(
        text(&update).contains("version 0 to 1"),
        "{}",
        text(&update)
    );
    assert_eq!(
        fs::read_to_string(dir.join("extension.js")).unwrap(),
        include_str!("../../extension/extension.js")
    );

    // Uninstall removes our folder and nothing else.
    let gone = extension(home.path(), None, &["uninstall"]);
    assert!(gone.status.success(), "{}", text(&gone));
    assert!(
        text(&gone).contains("removed the folder"),
        "{}",
        text(&gone)
    );
    assert!(!dir.exists());
    assert!(other.join("metadata.json").exists());
    let again = extension(home.path(), None, &["uninstall"]);
    assert!(again.status.success());
    assert!(
        text(&again).contains("nothing was removed"),
        "{}",
        text(&again)
    );
}

#[test]
fn extension_install_never_touches_a_folder_that_is_not_ours() {
    let home = tempdir().unwrap();
    let dir = installed(home.path());
    fs::create_dir_all(&dir).unwrap();
    fs::write(
        dir.join("metadata.json"),
        r#"{"uuid":"someone-else@example.org"}"#,
    )
    .unwrap();
    fs::write(dir.join("extension.js"), "// theirs").unwrap();
    for command in ["install", "uninstall"] {
        let output = extension(home.path(), None, &[command]);
        assert!(!output.status.success(), "{command}: {}", text(&output));
        assert!(text(&output).contains("not"), "{}", text(&output));
        assert_eq!(
            fs::read_to_string(dir.join("extension.js")).unwrap(),
            "// theirs"
        );
    }
}

#[test]
fn extension_commands_talk_to_the_shell_on_the_bus_they_are_given() {
    let shell = LiveShell::start();
    let home = tempdir().unwrap();
    let bus = shell.bus_address();

    // The harness Shell loaded and enabled the helper from its own folder.
    let status = extension(home.path(), Some(&bus), &["status"]);
    let out = text(&status);
    assert!(
        out.contains("running Shell: version 1, enabled: yes, active: yes"),
        "{out}"
    );
    assert!(out.contains("helper on the session bus: yes"), "{out}");
    assert!(out.contains("installed: no"), "{out}");

    // Install writes only into the private HOME. The Shell knows the extension already, and
    // it is enabled, so nothing is enabled again.
    let install = extension(home.path(), Some(&bus), &["install"]);
    let out = text(&install);
    assert!(install.status.success(), "{out}");
    assert!(out.contains("created the folder"), "{out}");
    assert!(!out.contains("enabled "), "{out}");
    assert!(shell.extension_enabled());

    // Uninstall disables our uuid in that Shell, and removes the private folder.
    let uninstall = extension(home.path(), Some(&bus), &["uninstall"]);
    let out = text(&uninstall);
    assert!(uninstall.status.success(), "{out}");
    assert!(out.contains(&format!("disabled {UUID}")), "{out}");
    assert!(!installed(home.path()).exists());
    assert!(!shell.extension_enabled());

    // Install enables it again, because the Shell knows the uuid.
    let again = extension(home.path(), Some(&bus), &["install"]);
    let out = text(&again);
    assert!(again.status.success(), "{out}");
    assert!(out.contains(&format!("enabled {UUID}")), "{out}");
    assert!(shell.extension_enabled());
}
