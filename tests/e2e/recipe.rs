//! Recipes through the binary: the example over MCP, and `run` and `validate` of the CLI
//! with their exit codes. Every run writes into a folder of the test, and the CLI tests give
//! the program a private HOME, so nothing lands in the Videos folder of the developer.

use std::io::{BufRead, BufReader};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::tempdir;

use crate::client::{Flavor, Private, Server, eventually};
use crate::lifecycle::assert_finished;

fn example() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/text-editor.yaml")
}

fn result_of(dir: &Path) -> Value {
    let text = std::fs::read_to_string(dir.join("result.json")).expect("result.json");
    serde_json::from_str(&text).expect("result.json is JSON")
}

fn assert_example_result(dir: &Path) {
    let result = result_of(dir);
    assert_eq!(result["status"], "passed", "{result:#}");
    let steps = result["steps"].as_array().unwrap();
    assert_eq!(steps.len(), 7, "{result:#}");
    for step in steps {
        assert_eq!(step["status"], "passed", "{step}");
        assert!(step["started_ms"].as_f64().unwrap() >= step["planned_ms"].as_f64().unwrap());
    }
    let files: Vec<&str> = result["files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(files.contains(&"recording.webm"), "{files:?}");
    assert!(
        files.iter().any(|f| f.ends_with("editor-with-text.png")),
        "{files:?}"
    );
    assert_finished(&dir.join("recording.webm"));
    for file in &files {
        let mode = dir.join(file).metadata().unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{file}");
    }
    assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
    // The typed text is not in the result: its length is.
    assert_eq!(steps[2]["detail"]["chars"], "Zdravo, svete".chars().count());
    assert!(!result.to_string().contains("Zdravo"));
}

fn example_over_mcp(flavor: Flavor) {
    let private = Private::new();
    let out = tempdir().unwrap();
    let dir = out.path().join("run");
    let mut server = Server::start_with(flavor, Some(&private));

    let checked = server
        .call(
            "recipe_validate",
            json!({"path": example().display().to_string()}),
        )
        .ok();
    assert_eq!(checked.structured["valid"], true, "{}", checked.raw);
    assert_eq!(checked.structured["steps"], 7);

    let started = server
        .call(
            "recipe_run",
            json!({"path": example().display().to_string(), "output_dir": dir.display().to_string()}),
        )
        .ok();
    let run_id = started.structured["run_id"].as_str().unwrap().to_owned();
    assert_eq!(started.structured["output_dir"], dir.display().to_string());

    // recipe_run came back at once. Follow the run, 25 s at most per call.
    let status = eventually("the example run ends", Duration::from_secs(180), || {
        let status = server
            .call("recipe_status", json!({"run_id": run_id, "wait": 25}))
            .ok();
        (!matches!(
            status.structured["status"].as_str(),
            Some("starting" | "running")
        ))
        .then_some(status)
    });
    assert_eq!(status.structured["status"], "passed", "{}", status.raw);
    assert_eq!(status.structured["steps_done"], 7);
    assert_example_result(&dir);

    // The run opened a desktop and closed it again: nothing is left, even before exit.
    private.wait_clean(Duration::from_secs(10));
    server.close_stdin();
    assert!(server.wait_exit(Duration::from_secs(30)).success());
}

#[test]
fn the_example_recipe_runs_over_mcp_without_a_handshake() {
    example_over_mcp(Flavor::Stateless);
}

#[test]
fn the_example_recipe_runs_over_mcp_with_a_handshake() {
    example_over_mcp(Flavor::Handshake);
}

/// The CLI, with the output it printed.
struct Cli {
    child: Child,
    stdout: Arc<Mutex<String>>,
    stderr: Arc<Mutex<String>>,
}

impl Cli {
    fn spawn(args: &[&str], private: &Private, home: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_gnome-desktop-mcp"))
            .args(args)
            .env("XDG_RUNTIME_DIR", private.runtime.path())
            .env("TMPDIR", private.temp.path())
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home.join("config"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start the program");
        let collect = |pipe: Box<dyn std::io::Read + Send>| {
            let text = Arc::new(Mutex::new(String::new()));
            let sink = text.clone();
            thread::spawn(move || {
                for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                    let mut text = sink.lock().unwrap();
                    text.push_str(&line);
                    text.push('\n');
                }
            });
            text
        };
        let stdout = collect(Box::new(child.stdout.take().unwrap()));
        let stderr = collect(Box::new(child.stderr.take().unwrap()));
        Self {
            child,
            stdout,
            stderr,
        }
    }

    fn stdout(&self) -> String {
        self.stdout.lock().unwrap().clone()
    }

    fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    fn signal(&self, signal: rustix::process::Signal) {
        let pid = rustix::process::Pid::from_raw(i32::try_from(self.child.id()).unwrap()).unwrap();
        rustix::process::kill_process(pid, signal).unwrap();
    }

    /// Waits for the end and returns the exit code (`None` if a signal ended the program).
    fn finish(&mut self, timeout: Duration) -> Option<i32> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                // The reader threads need a moment to collect the last lines.
                thread::sleep(Duration::from_millis(200));
                return status.code();
            }
            assert!(
                Instant::now() < deadline,
                "the program did not end within {timeout:?}\nstderr:\n{}",
                self.stderr()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Cli {
    fn drop(&mut self) {
        // Only a program that this test started, and only if the test failed halfway.
        if matches!(self.child.try_wait(), Ok(None)) {
            self.signal(rustix::process::Signal::TERM);
            let _ = self.child.wait();
        }
    }
}

const QUICK: &str = "version: 1\nname: quick\nsteps:\n  - wait_for: { still: 300ms, timeout: 10s }\n  - screenshot: { name: still }\n";

fn write_recipe(dir: &Path, name: &str, text: &str) -> PathBuf {
    let file = dir.join(name);
    std::fs::write(&file, text).unwrap();
    file
}

#[test]
fn the_example_recipe_runs_from_the_command_line_and_exits_zero() {
    let private = Private::new();
    let work = tempdir().unwrap();
    let out = work.path().join("example-run");
    let mut cli = Cli::spawn(
        &[
            "run",
            example().to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
            "--json",
            "--var",
            "message=Zdravo, svete",
        ],
        &private,
        work.path(),
    );
    assert_eq!(
        cli.finish(Duration::from_secs(180)),
        Some(0),
        "{}",
        cli.stderr()
    );
    // The result is on stdout and is the file; progress is on stderr.
    let printed: Value = serde_json::from_str(&cli.stdout()).expect("stdout is the result");
    assert_eq!(printed, result_of(&out));
    assert!(
        cli.stderr().contains("step 1 launch: passed"),
        "{}",
        cli.stderr()
    );
    assert!(
        cli.stderr().contains("step 7 press: passed"),
        "{}",
        cli.stderr()
    );
    assert_example_result(&out);
    private.wait_clean(Duration::from_secs(10));
}

#[test]
fn without_out_the_run_goes_to_a_new_folder_in_the_videos_folder() {
    let private = Private::new();
    let home = tempdir().unwrap();
    let file = write_recipe(home.path(), "quick.yaml", QUICK);
    let mut cli = Cli::spawn(&["run", file.to_str().unwrap()], &private, home.path());
    assert_eq!(
        cli.finish(Duration::from_secs(120)),
        Some(0),
        "{}",
        cli.stderr()
    );

    let base = home.path().join("Videos/gnome-desktop-mcp");
    let runs: Vec<_> = std::fs::read_dir(&base).unwrap().flatten().collect();
    assert_eq!(runs.len(), 1);
    let name = runs[0].file_name().to_string_lossy().into_owned();
    assert!(name.starts_with("quick-"), "{name}");
    assert_eq!(
        runs[0].path().metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(result_of(&runs[0].path())["status"], "passed");
    assert!(
        cli.stdout().contains("recipe \"quick\": passed"),
        "{}",
        cli.stdout()
    );
    private.wait_clean(Duration::from_secs(10));
}

#[test]
fn a_failing_recipe_exits_one_and_names_the_step() {
    let private = Private::new();
    let work = tempdir().unwrap();
    let file = write_recipe(
        work.path(),
        "fail.yaml",
        "version: 1\nname: fail\nsteps:\n  - sleep: 10ms\n  - assert: { window: \"No such window\", timeout: 500ms }\n",
    );
    let out = work.path().join("out");
    let mut cli = Cli::spawn(
        &[
            "run",
            file.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
        &private,
        work.path(),
    );
    assert_eq!(
        cli.finish(Duration::from_secs(120)),
        Some(1),
        "{}",
        cli.stderr()
    );
    assert!(
        cli.stdout().contains("failed at step 2 (assert)"),
        "{}",
        cli.stdout()
    );
    let result = result_of(&out);
    assert_eq!(result["failure"]["step"], 2);
    assert_eq!(result["failure"]["code"], "assertion_failed");
    assert!(
        out.join(result["failure"]["screenshot"].as_str().unwrap())
            .is_file()
    );
    private.wait_clean(Duration::from_secs(10));
}

#[test]
fn an_invalid_recipe_or_wrong_usage_exits_two_and_starts_nothing() {
    let private = Private::new();
    let work = tempdir().unwrap();
    let bad = write_recipe(
        work.path(),
        "bad.yaml",
        "version: 1\nname: bad\nsteps:\n  - click: { x: 99999, y: 1 }\n  - press: ctrl+nonsense\n  - nope: 1\n",
    );
    for command in ["run", "validate"] {
        let mut cli = Cli::spawn(&[command, bad.to_str().unwrap()], &private, work.path());
        assert_eq!(cli.finish(Duration::from_secs(30)), Some(2), "{command}");
        let err = cli.stderr();
        for step in ["step 1", "step 2", "step 3"] {
            assert!(err.contains(step), "{command}: {err}");
        }
        assert!(err.contains("line 4"), "{err}");
    }
    // As JSON, on stdout.
    let mut cli = Cli::spawn(
        &["validate", bad.to_str().unwrap(), "--json"],
        &private,
        work.path(),
    );
    assert_eq!(cli.finish(Duration::from_secs(30)), Some(2));
    let printed: Value = serde_json::from_str(&cli.stdout()).unwrap();
    assert_eq!(printed["valid"], false);
    assert_eq!(printed["problems"].as_array().unwrap().len(), 3);

    // A variable that the file does not declare, a missing file, a bad --var.
    let good = write_recipe(work.path(), "good.yaml", QUICK);
    for args in [
        vec!["run", good.to_str().unwrap(), "--var", "nope=1"],
        vec!["run", "/nonexistent/recipe.yaml"],
        vec!["run", good.to_str().unwrap(), "--var", "no-equals-sign"],
        vec!["validate", good.to_str().unwrap(), "--var", "nope=1"],
        vec!["run"],
    ] {
        let mut cli = Cli::spawn(&args, &private, work.path());
        assert_eq!(
            cli.finish(Duration::from_secs(30)),
            Some(2),
            "{args:?}: {}",
            cli.stderr()
        );
    }

    // The folder of a former run is refused, and its result stays as it is.
    let former = work.path().join("former");
    std::fs::create_dir(&former).unwrap();
    std::fs::write(former.join("result.json"), "{}").unwrap();
    let mut cli = Cli::spawn(
        &[
            "run",
            good.to_str().unwrap(),
            "--out",
            former.to_str().unwrap(),
        ],
        &private,
        work.path(),
    );
    assert_eq!(
        cli.finish(Duration::from_secs(30)),
        Some(2),
        "{}",
        cli.stderr()
    );
    assert!(cli.stderr().contains("former run"), "{}", cli.stderr());
    assert_eq!(
        std::fs::read_to_string(former.join("result.json")).unwrap(),
        "{}"
    );
    assert!(private.leftovers().is_empty());
}

#[test]
fn validate_shows_the_schedule_and_exits_zero() {
    let private = Private::new();
    let work = tempdir().unwrap();
    let mut cli = Cli::spawn(
        &["validate", example().to_str().unwrap()],
        &private,
        work.path(),
    );
    assert_eq!(
        cli.finish(Duration::from_secs(30)),
        Some(0),
        "{}",
        cli.stderr()
    );
    let out = cli.stdout();
    assert!(out.contains("recipe \"text-editor\" is valid"), "{out}");
    assert!(out.contains("step   1  launch"), "{out}");
    assert!(private.leftovers().is_empty());
}

fn interrupted(signal: rustix::process::Signal, code: i32) {
    let private = Private::new();
    let work = tempdir().unwrap();
    let file = write_recipe(
        work.path(),
        "long.yaml",
        "version: 1\nname: long\nrecord: true\nsteps:\n  - wait_for: { window: \"no such window\", timeout: 25s }\n",
    );
    let out = work.path().join("out");
    let mut cli = Cli::spawn(
        &[
            "run",
            file.to_str().unwrap(),
            "--out",
            out.to_str().unwrap(),
        ],
        &private,
        work.path(),
    );
    eventually("the wait starts", Duration::from_secs(120), || {
        cli.stderr()
            .contains("step 1 wait_for: started")
            .then_some(())
    });
    assert!(!private.leftovers().is_empty(), "the desktop is there");

    let signalled = Instant::now();
    cli.signal(signal);
    assert_eq!(
        cli.finish(Duration::from_secs(60)),
        Some(code),
        "{}",
        cli.stderr()
    );
    // A clean cancel: the wait would have taken 25 s.
    assert!(signalled.elapsed() < Duration::from_secs(20));
    let result = result_of(&out);
    assert_eq!(result["status"], "cancelled");
    assert_eq!(result["steps"][0]["status"], "cancelled");
    assert!(cli.stdout().contains("cancelled"), "{}", cli.stdout());
    // The recording of the cancelled run is a finished file.
    assert_finished(&out.join("recording.webm"));
    private.wait_clean(Duration::from_secs(10));
}

#[test]
fn ctrl_c_cancels_the_run_cleanly_and_exits_130() {
    interrupted(rustix::process::Signal::INT, 130);
}

#[test]
fn sigterm_cancels_the_run_cleanly_and_exits_143() {
    interrupted(rustix::process::Signal::TERM, 143);
}
