//! The GTK fixture app of the integration tests, started through the server.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::{Value, json};

use crate::client::{Server, eventually};

pub const WAIT: Duration = Duration::from_secs(20);

pub struct Fixture {
    log: PathBuf,
    /// Widget bounds relative to the window: `[x, y, width, height]`.
    bounds: Value,
    frame: [i64; 4],
    pub window_id: u64,
}

impl Fixture {
    /// Starts the fixture with `app_launch` and waits until its window stopped moving.
    pub fn launch(server: &mut Server, desktop_id: &str, log: &Path) -> Self {
        Self::launch_with(server, desktop_id, log, &[])
    }

    /// Like [`Self::launch`], with more environment (see `tests/fixture/app.py`).
    pub fn launch_with(
        server: &mut Server,
        desktop_id: &str,
        log: &Path,
        extra_env: &[(&str, &str)],
    ) -> Self {
        let mut env = serde_json::Map::new();
        env.insert("GDM_FIXTURE_LOG".into(), json!(log));
        for (key, value) in extra_env {
            env.insert((*key).into(), json!(value));
        }
        let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixture/app.py");
        let launched = server
            .call(
                "app_launch",
                json!({
                    "desktop_id": desktop_id,
                    // Not `python3` from PATH: version managers put one there without GTK.
                    "command": ["/usr/bin/python3", script],
                    "env": env,
                }),
            )
            .ok();
        let window = &launched.structured["window"];
        assert_eq!(window["title"], "GDM Fixture", "{}", launched.raw);
        let mut fixture = Fixture {
            log: log.to_owned(),
            bounds: Value::Null,
            frame: [0; 4],
            window_id: window["id"].as_u64().unwrap(),
        };

        // The window is placed and resized after it appears. It has settled when the screen
        // was still for a while and neither its frame nor its layout changed meanwhile.
        let mut last = None;
        eventually("the fixture window settles", WAIT * 2, || {
            server
                .call(
                    "wait_for",
                    json!({"desktop_id": desktop_id, "still_ms": 500, "timeout": 15}),
                )
                .ok();
            let status = server
                .call("desktop_status", json!({"desktop_id": desktop_id}))
                .ok();
            let frame = status.structured["windows"]
                .as_array()?
                .iter()
                .find(|w| w["id"] == fixture.window_id)
                .map(|w| {
                    let f = &w["frame"];
                    ["x", "y", "width", "height"].map(|k| f[k].as_i64().unwrap())
                })?;
            let layout = fixture.events("layout").pop()?["bounds"].clone();
            let state = (frame, layout.clone());
            if last.as_ref() == Some(&state) {
                fixture.bounds = layout;
                fixture.frame = frame;
                return Some(());
            }
            last = Some(state);
            None
        });
        fixture
    }

    fn all_events(&self) -> Vec<Value> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }

    /// Where the window was when the fixture settled: `[x, y, width, height]`.
    pub fn frame(&self) -> [i64; 4] {
        self.frame
    }

    pub fn events(&self, kind: &str) -> Vec<Value> {
        self.all_events()
            .into_iter()
            .filter(|e| e["event"] == kind)
            .collect()
    }

    /// Waits for an event of `kind` that matches, after the first `skip` of that kind.
    pub fn wait_event(
        &self,
        what: &str,
        kind: &str,
        skip: usize,
        matches: impl Fn(&Value) -> bool,
    ) -> Value {
        eventually(what, WAIT, || {
            self.events(kind)
                .into_iter()
                .skip(skip)
                .find(|e| matches(e))
        })
    }

    pub fn text(&self, widget: &str) -> String {
        self.events("text")
            .into_iter()
            .rfind(|e| e["widget"] == widget)
            .and_then(|e| e["text"].as_str().map(str::to_owned))
            .unwrap_or_default()
    }

    pub fn wait_text(&self, widget: &str, expected: &str) {
        eventually(&format!("{widget} holds {expected:?}"), WAIT, || {
            (self.text(widget) == expected).then_some(())
        });
    }

    /// The centre of a widget in logical desktop pixels.
    pub fn center(&self, widget: &str) -> (f64, f64) {
        let b = &self.bounds[widget];
        let v = |i: usize| {
            b[i].as_f64()
                .unwrap_or_else(|| panic!("no bounds for {widget}"))
        };
        (
            self.frame[0] as f64 + v(0) + v(2) / 2.0,
            self.frame[1] as f64 + v(1) + v(3) / 2.0,
        )
    }
}
