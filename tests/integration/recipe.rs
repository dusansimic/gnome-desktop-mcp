//! Recipes against real desktops, through the MCP tools: the order of steps as the fixture
//! app sees it, cancel, failures, repeats, and the rules about the desktop that a recipe uses.
//!
//! The recipes open their own desktop unless a test needs the fixture window at a known
//! place. Nothing here writes into the Videos folder: every run has its own output folder.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gnome_desktop_mcp::desktop::Registry;
use gnome_desktop_mcp::error::Error;
use gnome_desktop_mcp::mcp::Server;
use gnome_desktop_mcp::mcp::results::Output;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use crate::support::{Fixture, Footprint, eventually, open, options, reserve};

const FIXTURE_TITLE: &str = "GDM Fixture";

/// A server (without the stdio part) and a folder for what its runs write.
struct Env {
    registry: Arc<Registry>,
    server: Server,
    dir: TempDir,
}

impl Env {
    fn new() -> Self {
        let registry = Arc::new(Registry::new());
        Self {
            server: Server::new(registry.clone()),
            registry,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    async fn call(&self, tool: &str, args: Value) -> Result<Output, Error> {
        let args = args.as_object().expect("arguments are an object").clone();
        self.server
            .run_tool(tool, args, CancellationToken::new())
            .await
    }

    async fn ok(&self, tool: &str, args: Value) -> Output {
        self.call(tool, args)
            .await
            .unwrap_or_else(|e| panic!("{tool} failed: {e}"))
    }

    async fn code(&self, tool: &str, args: Value) -> String {
        match self.call(tool, args).await {
            Ok(out) => panic!("{tool} was meant to fail: {}", out.structured),
            Err(e) => e.code().to_owned(),
        }
    }

    /// The fixture app and its log, as variables of a recipe.
    fn vars(&self) -> (PathBuf, Value) {
        let log = self.dir.path().join("fixture.jsonl");
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/app.py");
        let vars =
            json!({"script": script.display().to_string(), "log": log.display().to_string()});
        (log, vars)
    }

    /// Starts a run on its own desktop, with its own output folder.
    async fn start(&self, recipe: &str, mut vars: Value, folder: &str) -> (String, PathBuf) {
        vars.as_object_mut()
            .unwrap()
            .extend(self.vars().1.as_object().unwrap().clone());
        let out = self.dir.path().join(folder);
        let started = self
            .ok(
                "recipe_run",
                json!({"recipe": recipe, "vars": vars, "output_dir": out.display().to_string()}),
            )
            .await;
        (
            started.structured["run_id"].as_str().unwrap().to_owned(),
            out,
        )
    }

    /// Waits until the run has ended and returns its status.
    async fn finished(&self, run_id: &str) -> Output {
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            let out = self
                .ok("recipe_status", json!({"run_id": run_id, "wait": 5}))
                .await;
            let status = out.structured["status"].as_str().unwrap().to_owned();
            if !matches!(status.as_str(), "starting" | "running") {
                return out;
            }
            assert!(
                Instant::now() < deadline,
                "the run never ended: {}",
                out.structured
            );
        }
    }

    /// `result.json` of a run folder.
    fn result(out: &Path) -> Value {
        let text = std::fs::read_to_string(out.join("result.json")).expect("result.json");
        serde_json::from_str(&text).expect("result.json is JSON")
    }

    /// The desktop id of a run, once it has one.
    async fn desktop_of(&self, run_id: &str) -> String {
        eventually_async("the run has a desktop", || async {
            let out = self.ok("recipe_status", json!({"run_id": run_id})).await;
            out.structured["desktop_id"].as_str().map(str::to_owned)
        })
        .await
    }
}

async fn eventually_async<T, F: Future<Output = Option<T>>>(
    what: &str,
    mut check: impl FnMut() -> F,
) -> T {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(value) = check().await {
            return value;
        }
        assert!(Instant::now() < deadline, "timed out: {what}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The start of every recipe: the fixture app on the desktop, window up, screen still.
const HEAD: &str = r#"version: 1
vars: { script: null, log: null }
steps:
  - launch: { command: ["/usr/bin/python3", "${script}"], env: { GDM_FIXTURE_LOG: "${log}" } }
  - wait_for: { window: "GDM Fixture", timeout: 20s }
  - wait_for: { still: 500ms, timeout: 15s }
"#;

/// A recipe from a name, settings and the steps after [`HEAD`]. `top` is added before the
/// steps (for example `every:`).
fn recipe(name: &str, top: &str, steps: &str) -> String {
    let head = HEAD.replace("steps:\n", &format!("name: {name}\n{top}\nsteps:\n"));
    format!("{head}{steps}")
}

fn keys(fixture_log: &Path) -> Vec<Value> {
    std::fs::read_to_string(fixture_log)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|e| e["event"] == "key")
        .collect()
}

fn key_names(log: &Path) -> Vec<String> {
    keys(log)
        .iter()
        .filter_map(|e| e["name"].as_str().map(str::to_owned))
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn steps_run_in_order_on_time_and_the_run_leaves_a_private_folder() {
    let _slot = reserve(1).await;
    let env = Env::new();
    let (log, _) = env.vars();
    let text = recipe(
        "order",
        "every: 200ms",
        "  - press: a\n  - press: b\n  - press: c\n    after: 300ms\n  - screenshot: shot\n",
    );
    let (run_id, out) = env.start(&text, json!({}), "run").await;
    let status = env.finished(&run_id).await;
    assert_eq!(
        status.structured["status"], "passed",
        "{}",
        status.structured
    );

    // The app saw the keys in the order of the file.
    eventually("three keys", Duration::from_secs(10), || {
        (key_names(&log).len() >= 3).then_some(())
    })
    .await;
    let names: Vec<String> = key_names(&log)
        .into_iter()
        .filter(|n| "abc".contains(n.as_str()))
        .collect();
    assert_eq!(names, ["a", "b", "c"]);
    let times: Vec<f64> = keys(&log)
        .iter()
        .filter(|e| ["a", "b", "c"].contains(&e["name"].as_str().unwrap_or("")))
        .map(|e| e["t"].as_f64().unwrap())
        .collect();
    // The exact times are in result.json, checked below. What the app saw is shifted by the
    // delay of the compositor, so only a rough check is made here.
    assert!(times[2] - times[0] > 0.3, "{times:?}");
    assert!(times[2] - times[0] < 1.5, "{times:?}");

    let result = Env::result(&out);
    assert_eq!(result["status"], "passed");
    assert_eq!(result["opened_desktop"], true);
    let steps = result["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 7);
    for step in steps {
        assert_eq!(step["status"], "passed", "{step}");
        // Nothing starts before its planned time.
        assert!(
            step["started_ms"].as_f64().unwrap() >= step["planned_ms"].as_f64().unwrap(),
            "{step}"
        );
        assert!(step["late_ms"].as_f64().unwrap() >= 0.0);
    }
    let shot = steps[6]["files"][0].as_str().unwrap();
    assert!(out.join(shot).metadata().unwrap().len() > 0);
    assert_eq!(out.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    for file in ["result.json", shot] {
        let mode = out.join(file).metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{file}");
    }
    // The desktop of the run is closed again.
    assert!(env.registry.ids().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_in_the_middle_of_a_drag_releases_the_button() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let (from, to) = (fixture.center("button"), fixture.center("drop-target"));
    let (desktop, _slot) = desktop.detach();
    let env = Env::new();
    let id = env.registry.insert(desktop).unwrap();

    let text = "version: 1\nname: drag\nvars: { x1: null, y1: null, x2: null, y2: null }\nsteps:\n  - drag: { from: { x: \"${x1}\", y: \"${y1}\" }, to: { x: \"${x2}\", y: \"${y2}\" }, duration: 20s }\n";
    let vars = json!({"x1": from.0.round().to_string(), "y1": from.1.round().to_string(), "x2": to.0.round().to_string(), "y2": to.1.round().to_string()});
    let out = env.dir.path().join("drag");
    let started = env
        .ok(
            "recipe_run",
            json!({"recipe": text, "vars": vars, "desktop_id": id, "output_dir": out.display().to_string()}),
        )
        .await;
    let run_id = started.structured["run_id"].as_str().unwrap().to_owned();

    // The button goes down, and stays down while the pointer travels.
    fixture
        .wait_event("the drag presses the button", "click", 0, |e| {
            e["widget"] == "button"
        })
        .await;
    assert!(fixture.events_of("release").is_empty());
    let status = env.ok("recipe_status", json!({"run_id": run_id})).await;
    assert_eq!(status.structured["status"], "running");
    assert_eq!(status.structured["current"]["action"], "drag");

    let cancelled_at = Instant::now();
    let cancelled = env.ok("recipe_cancel", json!({"run_id": run_id})).await;
    assert_eq!(
        cancelled.structured["status"], "cancelled",
        "{}",
        cancelled.structured
    );
    // The cancel returns when the button is up, long before the 20 s drag would end.
    assert!(cancelled_at.elapsed() < Duration::from_secs(5));
    // The app logs the release a moment after the compositor sent it, so wait a little.
    tokio::time::timeout(
        Duration::from_secs(3),
        fixture.wait_event("the release", "release", 0, |_| true),
    )
    .await
    .expect("the button was not released by the cancel");
    assert_eq!(
        fixture.events_of("release").len(),
        1,
        "{:?}",
        fixture.events()
    );

    let result = Env::result(&out);
    assert_eq!(result["status"], "cancelled");
    assert_eq!(result["steps"][0]["status"], "cancelled");
    assert!(result["failure"].is_null());

    // The desktop stays open and works: the next click lands as a click.
    let clicks = fixture.events_of("click").len();
    env.ok(
        "pointer_click",
        json!({"desktop_id": id, "x": from.0.round(), "y": from.1.round()}),
    )
    .await;
    fixture
        .wait_event("a click after the cancel", "click", clicks, |e| {
            e["widget"] == "button"
        })
        .await;
    env.ok("desktop_close", json!({"desktop_id": id})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_a_recipe_runs_manual_input_is_busy_and_reading_still_works() {
    let desktop = open(options()).await;
    let fixture = Fixture::launch(&desktop).await;
    let (desktop, _slot) = desktop.detach();
    let env = Env::new();
    let id = env.registry.insert(desktop).unwrap();

    let text = "version: 1\nname: busy\nsteps:\n  - wait_for: { window: \"no such window\", timeout: 20s }\n";
    let out = env.dir.path().join("busy");
    let started = env
        .ok(
            "recipe_run",
            json!({"recipe": text, "desktop_id": id, "output_dir": out.display().to_string()}),
        )
        .await;
    let run_id = started.structured["run_id"].as_str().unwrap().to_owned();

    for (tool, args) in [
        ("pointer_click", json!({"desktop_id": id, "x": 10, "y": 10})),
        ("pointer_move", json!({"desktop_id": id, "x": 10, "y": 10})),
        ("type_text", json!({"desktop_id": id, "text": "x"})),
        ("press_key", json!({"desktop_id": id, "key": "a"})),
        ("app_launch", json!({"desktop_id": id, "command": ["true"]})),
        ("record_start", json!({"desktop_id": id})),
    ] {
        assert_eq!(env.code(tool, args).await, "desktop_busy", "{tool}");
    }
    // A second recipe on the same desktop is refused as well.
    assert_eq!(
        env.code("recipe_run", json!({"recipe": text, "desktop_id": id, "output_dir": env.dir.path().join("second").display().to_string()}))
            .await,
        "desktop_busy"
    );
    // Reading is allowed.
    let status = env.ok("desktop_status", json!({"desktop_id": id})).await;
    assert_eq!(status.structured["recipe_run"], run_id.as_str());
    env.ok("screenshot", json!({"desktop_id": id})).await;
    env.ok("pointer_position", json!({"desktop_id": id})).await;
    env.ok("ui_find", json!({"desktop_id": id, "role": "button"}))
        .await;
    let waited = env
        .ok(
            "wait_for",
            json!({"desktop_id": id, "window_title": FIXTURE_TITLE, "timeout": 5}),
        )
        .await;
    assert_eq!(waited.structured["matched"], true);
    assert!(fixture.events_of("click").is_empty(), "nothing was clicked");

    // A recipe given a desktop leaves it open, and manual input works again afterwards.
    env.ok("recipe_cancel", json!({"run_id": run_id})).await;
    env.ok("press_key", json!({"desktop_id": id, "key": "a"}))
        .await;
    env.ok("desktop_close", json!({"desktop_id": id})).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_assert_stops_the_run_takes_a_screenshot_and_names_the_step() {
    let _slot = reserve(1).await;
    let env = Env::new();
    let (log, _) = env.vars();
    let text = recipe(
        "failing",
        "record: true\nevery: 200ms",
        "  - press: a\n  - assert: { window: \"No such window\", timeout: 1s }\n  - press: b\n",
    );
    let (run_id, out) = env.start(&text, json!({}), "failing").await;
    let status = env.finished(&run_id).await;
    assert_eq!(status.structured["status"], "failed");
    let failure = &status.structured["failure"];
    assert_eq!(failure["step"], 5, "{failure}");
    assert_eq!(failure["code"], "assertion_failed");
    assert_eq!(failure["action"], "assert");
    // The status carries the picture of the failure, so an agent sees why.
    assert!(
        status.content.len() >= 2,
        "an image after the text: {:?}",
        status.content.len()
    );
    let shot = out.join(failure["screenshot"].as_str().unwrap());
    assert!(shot.metadata().unwrap().len() > 0);

    // The step after the failed one did not run. The key before it did.
    assert_eq!(
        key_names(&log)
            .into_iter()
            .filter(|n| n == "a" || n == "b")
            .collect::<Vec<_>>(),
        ["a"]
    );
    let result = Env::result(&out);
    assert_eq!(result["steps"].as_array().unwrap().len(), 5);
    assert_eq!(result["steps"][4]["error"]["code"], "assertion_failed");
    // The recording of the whole run is finished on the failure path as well.
    let files: Vec<&str> = result["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(files.contains(&"recording.webm"), "{files:?}");
    assert!(out.join("recording.webm").metadata().unwrap().len() > 0);
    assert!(
        env.registry.ids().is_empty(),
        "the desktop of the run is closed"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn continue_on_error_goes_on_and_counts_the_failure() {
    let _slot = reserve(1).await;
    let env = Env::new();
    let (log, _) = env.vars();
    let text = recipe(
        "continue",
        "every: 200ms",
        "  - assert: { window: \"No such window\", timeout: 500ms }\n    continue_on_error: true\n  - press: b\n",
    );
    let (run_id, out) = env.start(&text, json!({}), "continue").await;
    let status = env.finished(&run_id).await;
    assert_eq!(
        status.structured["status"], "passed",
        "{}",
        status.structured
    );
    assert_eq!(status.structured["ignored_failures"], 1);
    let result = Env::result(&out);
    assert_eq!(result["steps"][3]["status"], "failed");
    assert_eq!(result["steps"][3]["continued"], true);
    assert_eq!(result["steps"][4]["status"], "passed");
    eventually(
        "the key after the failed step",
        Duration::from_secs(10),
        || key_names(&log).contains(&"b".to_owned()).then_some(()),
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn repeats_run_the_steps_again_on_their_own_clock() {
    let _slot = reserve(1).await;
    let env = Env::new();
    let (log, _) = env.vars();
    let text = recipe(
        "repeats",
        "every: 100ms\nrepeat: { times: 3, every: 1s }",
        "  - press: a\n  - press: b\n",
    );
    let (run_id, out) = env.start(&text, json!({}), "repeats").await;
    let status = env.finished(&run_id).await;
    assert_eq!(
        status.structured["status"], "passed",
        "{}",
        status.structured
    );

    let result = Env::result(&out);
    let repeats = result["repeats"].as_array().unwrap();
    assert_eq!(repeats.len(), 3);
    for (i, repeat) in repeats.iter().enumerate() {
        let started = repeat["started_ms"].as_f64().unwrap();
        assert!(started >= 1000.0 * i as f64, "{repeat}");
    }
    let wanted: Vec<String> = ["a", "b"]
        .repeat(3)
        .into_iter()
        .map(str::to_owned)
        .collect();
    eventually("six keys", Duration::from_secs(10), || {
        let got: Vec<String> = key_names(&log)
            .into_iter()
            .filter(|n| n == "a" || n == "b")
            .collect();
        (got == wanted).then_some(())
    })
    .await;
    // 3 repeats x 5 steps.
    assert_eq!(result["steps"].as_array().unwrap().len(), 15);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn typed_text_and_variable_values_are_not_written_to_results() {
    let _slot = reserve(1).await;
    let env = Env::new();
    let (log, _) = env.vars();
    let secret = "hunter2-very-secret";
    // The same start as the other recipes, with one more variable.
    let text = recipe("secrets", "", "").replace(
        "vars: { script: null, log: null }",
        "vars: { script: null, log: null, secret: null }",
    ) + "  - type: \"${secret}\"\n    name: type-the-password\n  - activate: \"${secret}\"\n";
    let (run_id, out) = env.start(&text, json!({"secret": secret}), "secrets").await;
    let status = env.finished(&run_id).await;
    assert_eq!(
        status.structured["status"], "failed",
        "{}",
        status.structured
    );
    assert_eq!(status.structured["failure"]["code"], "window_not_found");

    let file = std::fs::read_to_string(out.join("result.json")).unwrap();
    assert!(!file.contains(secret), "result.json holds the secret");
    assert!(!status.structured.to_string().contains(secret));
    for block in &status.content {
        assert!(!format!("{block:?}").contains(secret));
    }
    // The text did reach the app, so the test shows what it should.
    assert_eq!(
        key_names(&log)[..7],
        ["h", "u", "n", "t", "e", "r", "2"],
        "the fixture saw the typing"
    );
    // The log of the step says how long the text was, not what it was.
    let result = Env::result(&out);
    assert_eq!(
        result["steps"][3]["detail"]["chars"],
        secret.chars().count()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn closing_a_desktop_cancels_its_recipe_and_reports_it() {
    let _slot = reserve(1).await;
    let env = Env::new();
    let text = "version: 1\nname: closing\nrecord: true\nsteps:\n  - wait_for: { window: \"no such window\", timeout: 20s }\n";
    let out = env.dir.path().join("closing");
    let started = env
        .ok(
            "recipe_run",
            json!({"recipe": text, "output_dir": out.display().to_string()}),
        )
        .await;
    let run_id = started.structured["run_id"].as_str().unwrap().to_owned();
    let id = env.desktop_of(&run_id).await;
    let footprint = {
        let lease = env.registry.lease(&id).await.unwrap();
        Footprint::of(&lease)
    };
    // Let the first step start.
    eventually_async("the wait runs", || async {
        let s = env.ok("recipe_status", json!({"run_id": run_id})).await;
        (s.structured["current"]["action"] == "wait_for").then_some(())
    })
    .await;

    let closed = env.ok("desktop_close", json!({"desktop_id": id})).await;
    assert_eq!(closed.structured["closed"], true);
    assert_eq!(closed.structured["recipe"]["run_id"], run_id.as_str());
    assert_eq!(closed.structured["recipe"]["status"], "cancelled");
    footprint.assert_clean();

    let result = Env::result(&out);
    assert_eq!(result["status"], "cancelled");
    assert!(out.join("recording.webm").metadata().unwrap().len() > 0);
    assert!(env.registry.ids().is_empty());
    // The finished run stays readable.
    let status = env.ok("recipe_status", json!({"run_id": run_id})).await;
    assert_eq!(status.structured["status"], "cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stopping_the_server_cancels_running_recipes_and_finishes_their_files() {
    let _slot = reserve(1).await;
    let env = Env::new();
    let text = "version: 1\nname: stopping\nrecord: true\nsteps:\n  - wait_for: { window: \"no such window\", timeout: 20s }\n";
    let out = env.dir.path().join("stopping");
    let started = env
        .ok(
            "recipe_run",
            json!({"recipe": text, "output_dir": out.display().to_string()}),
        )
        .await;
    let run_id = started.structured["run_id"].as_str().unwrap().to_owned();
    let id = env.desktop_of(&run_id).await;
    let footprint = {
        let lease = env.registry.lease(&id).await.unwrap();
        Footprint::of(&lease)
    };
    eventually_async("the wait runs", || async {
        let s = env.ok("recipe_status", json!({"run_id": run_id})).await;
        (s.structured["current"]["action"] == "wait_for").then_some(())
    })
    .await;

    // What the server does when it stops.
    env.server.runs().cancel_all().await;
    env.registry.close_all().await;
    footprint.assert_clean();
    assert_eq!(Env::result(&out)["status"], "cancelled");
    assert!(out.join("recording.webm").metadata().unwrap().len() > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_desktop_that_dies_in_the_middle_of_a_run_fails_the_run_and_leaves_nothing() {
    let _slot = reserve(1).await;
    let env = Env::new();
    let text = "version: 1\nname: dying\nsteps:\n  - wait_for: { window: \"no such window\", timeout: 20s }\n";
    let out = env.dir.path().join("dying");
    let started = env
        .ok(
            "recipe_run",
            json!({"recipe": text, "output_dir": out.display().to_string()}),
        )
        .await;
    let run_id = started.structured["run_id"].as_str().unwrap().to_owned();
    let id = env.desktop_of(&run_id).await;
    let (footprint, pid) = {
        let lease = env.registry.lease(&id).await.unwrap();
        (
            Footprint::of(&lease),
            lease.shell_pid().expect("the shell runs"),
        )
    };
    eventually_async("the wait runs", || async {
        let s = env.ok("recipe_status", json!({"run_id": run_id})).await;
        (s.structured["current"]["action"] == "wait_for").then_some(())
    })
    .await;

    // The shell is a process of this test's desktop: this is the pid that the test found.
    rustix::process::kill_process(
        rustix::process::Pid::from_raw(i32::try_from(pid).unwrap()).unwrap(),
        rustix::process::Signal::KILL,
    )
    .unwrap();
    let status = env.finished(&run_id).await;
    assert_eq!(
        status.structured["status"], "failed",
        "{}",
        status.structured
    );
    assert_eq!(status.structured["failure"]["code"], "desktop_closed");
    assert!(env.registry.ids().is_empty(), "the dead desktop is closed");
    footprint.wait_clean(Duration::from_secs(30));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_output_folder_with_a_former_run_is_refused_and_bad_recipes_start_nothing() {
    let env = Env::new();
    let text = "version: 1\nname: folders\nsteps:\n  - sleep: 1ms\n";
    let former = env.dir.path().join("former");
    std::fs::create_dir(&former).unwrap();
    std::fs::write(former.join("result.json"), "{}").unwrap();
    let code = env
        .code(
            "recipe_run",
            json!({"recipe": text, "output_dir": former.display().to_string()}),
        )
        .await;
    assert_eq!(code, "invalid_argument");
    assert_eq!(
        std::fs::read_to_string(former.join("result.json")).unwrap(),
        "{}"
    );

    assert_eq!(
        env.code(
            "recipe_run",
            json!({"recipe": text, "output_dir": "relative/dir"})
        )
        .await,
        "invalid_argument"
    );
    assert_eq!(
        env.code(
            "recipe_run",
            json!({"recipe": "version: 1\nname: x\nsteps: []\n"})
        )
        .await,
        "invalid_recipe"
    );
    assert_eq!(
        env.code(
            "recipe_run",
            json!({"recipe": text, "desktop_id": "d-nothing"})
        )
        .await,
        "unknown_desktop"
    );
    assert_eq!(
        env.code("recipe_status", json!({"run_id": "r-nothing"}))
            .await,
        "unknown_run"
    );
    assert_eq!(
        env.code("recipe_cancel", json!({"run_id": "r-nothing"}))
            .await,
        "unknown_run"
    );
    assert!(env.registry.ids().is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn validate_reports_all_problems_and_the_schedule_of_a_good_recipe() {
    let env = Env::new();
    let bad = "version: 1\nname: bad\nsteps:\n  - click: { x: 99999, y: 1 }\n  - press: not+a+key+at+all\n  - record_stop: {}\n  - nope: 1\n";
    let out = env.ok("recipe_validate", json!({"recipe": bad})).await;
    assert_eq!(out.structured["valid"], false);
    let problems = out.structured["problems"].as_array().unwrap();
    assert!(problems.len() >= 4, "{problems:#?}");
    for step in 1..=4 {
        assert!(
            problems.iter().any(|p| p["step"] == step),
            "step {step}: {problems:#?}"
        );
    }
    assert!(problems.iter().all(|p| p["line"].is_number()));

    let good = "version: 1\nname: good\nevery: 1s\nsteps:\n  - press: a\n  - press: b\n";
    let out = env.ok("recipe_validate", json!({"recipe": good})).await;
    assert_eq!(out.structured["valid"], true);
    assert_eq!(out.structured["schedule"][1]["at_ms"], 1000.0);
}

/// Plays `count` presses of a and b, one every 100 ms, and returns what the clock of the
/// runner reported and when the app saw each key.
async fn timed_presses(count: usize) -> (Vec<(f64, f64)>, Vec<f64>) {
    let _slot = reserve(1).await;
    let env = Env::new();
    let (log, _) = env.vars();
    let steps: String = (0..count)
        .map(|i| format!("  - press: {}\n", if i % 2 == 0 { "a" } else { "b" }))
        .collect();
    let text = recipe("timing", "every: 100ms", &steps);
    let (run_id, out) = env.start(&text, json!({}), "timing").await;
    let status = env.finished(&run_id).await;
    assert_eq!(
        status.structured["status"], "passed",
        "{}",
        status.structured
    );

    let result = Env::result(&out);
    // The presses are the steps after the three of the start.
    let planned_started: Vec<(f64, f64)> = result["steps"].as_array().unwrap()[3..]
        .iter()
        .map(|s| {
            (
                s["planned_ms"].as_f64().unwrap(),
                s["started_ms"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(planned_started.len(), count);
    let wanted: Vec<String> = (0..count)
        .map(|i| if i % 2 == 0 { "a" } else { "b" }.to_owned())
        .collect();
    let seen = eventually("every key reaches the app", Duration::from_secs(20), || {
        let got: Vec<Value> = keys(&log)
            .into_iter()
            .filter(|e| matches!(e["name"].as_str(), Some("a" | "b")))
            .collect();
        (got.len() >= count).then_some(got)
    })
    .await;
    let names: Vec<String> = seen
        .iter()
        .map(|e| e["name"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(names, wanted, "the keys arrived in the order of the steps");
    let times = seen.iter().map(|e| e["t"].as_f64().unwrap()).collect();
    (planned_started, times)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timing_presses_start_in_order_and_never_early() {
    let (steps, _) = timed_presses(20).await;
    for (planned, started) in &steps {
        assert!(
            started >= planned,
            "a step started early: {planned} ms planned, {started} ms"
        );
    }
    for pair in steps.windows(2) {
        assert!(pair[1].0 > pair[0].0 && pair[1].1 > pair[0].1, "{pair:?}");
    }
}

/// How exact is the clock? 100 presses, one every 100 ms; every start must be within 20 ms
/// of its plan. The app may see a key one frame of the compositor (17 ms at 60 Hz) later
/// than that, which the clock of the recipe has no say in. Slow, and sensitive to the load
/// of the machine, so it runs on request: `just test-timing`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "timing needs a quiet machine; run with `just test-timing`"]
async fn timing_hundred_presses_every_100_ms_start_within_20_ms_of_the_plan() {
    let (steps, seen) = timed_presses(100).await;

    let late: Vec<f64> = steps.iter().map(|(p, s)| s - p).collect();
    assert!(late.iter().all(|l| *l >= 0.0), "no step starts early");
    // The app saw the key some time after the step started. That delay is the same for every
    // key, except for jitter, so compare each key to the median offset from its plan.
    let offsets: Vec<f64> = seen
        .iter()
        .enumerate()
        .map(|(i, t)| (t - seen[0]) * 1000.0 - 100.0 * i as f64)
        .collect();
    let mut sorted = offsets.clone();
    sorted.sort_by(f64::total_cmp);
    let median = sorted[sorted.len() / 2];
    let seen_dev: Vec<f64> = offsets.iter().map(|o| (o - median).abs()).collect();

    let stats = |v: &[f64]| {
        (
            v.iter().sum::<f64>() / v.len() as f64,
            v.iter().copied().fold(0.0, f64::max),
        )
    };
    let (late_mean, late_max) = stats(&late);
    let (seen_mean, seen_max) = stats(&seen_dev);
    println!(
        "timing, 100 presses at 100 ms: runner late_ms mean {late_mean:.3} max {late_max:.3}; \
         app-observed deviation from plan mean {seen_mean:.3} ms max {seen_max:.3} ms"
    );
    assert!(late_max < 20.0, "a step started {late_max:.1} ms late");
    assert!(
        seen_max < 20.0 + 17.0,
        "a key reached the app {seen_max:.1} ms away from its plan"
    );
}
