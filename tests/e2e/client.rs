//! A raw JSON-RPC client over the stdio of the server: lines in, lines out. It speaks the
//! two protocol lifecycles by hand, so the tests do not depend on the SDK of the server.

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long a call may take before the test gives up on it.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(90);

/// The two lifecycles the server must serve.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flavor {
    /// 2026-07-28: no handshake; every request says who and what version it is.
    Stateless,
    /// 2025-11-25: `initialize`, then `notifications/initialized`.
    Handshake,
}

impl Flavor {
    pub const ALL: [Flavor; 2] = [Flavor::Stateless, Flavor::Handshake];

    pub fn version(self) -> &'static str {
        match self {
            Flavor::Stateless => "2026-07-28",
            Flavor::Handshake => "2025-11-25",
        }
    }
}

/// What a tool call returned.
#[derive(Debug, Clone)]
pub struct ToolResult {
    pub is_error: bool,
    pub structured: Value,
    pub content: Vec<Value>,
    pub raw: Value,
}

impl ToolResult {
    /// Fails the test with the whole result unless the call worked.
    pub fn ok(self) -> Self {
        assert!(!self.is_error, "the call failed: {}", self.raw);
        self
    }

    pub fn images(&self) -> Vec<&Value> {
        self.content
            .iter()
            .filter(|c| c["type"] == "image")
            .collect()
    }

    pub fn error_code(&self) -> &str {
        assert!(self.is_error, "the call worked: {}", self.raw);
        self.structured["code"].as_str().unwrap_or_default()
    }
}

/// A message that came from the server.
enum Line {
    Message(Value),
    /// Something on stdout that is not JSON: a bug, since stdout is for the protocol.
    Garbage(String),
}

pub struct Server {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<Line>,
    inbox: VecDeque<Value>,
    stderr: Arc<Mutex<String>>,
    flavor: Flavor,
    next_id: u64,
}

/// Directories and environment a server runs in, when a test wants to see what it leaves.
pub struct Private {
    pub runtime: tempfile::TempDir,
    pub temp: tempfile::TempDir,
}

impl Private {
    /// A runtime directory with only the PipeWire socket of the user, as the server needs
    /// it, and an empty temp directory.
    pub fn new() -> Self {
        let runtime = tempfile::tempdir().unwrap();
        let temp = tempfile::tempdir().unwrap();
        let real = PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR").expect("XDG_RUNTIME_DIR"))
            .join("pipewire-0");
        std::os::unix::fs::symlink(real, runtime.path().join("pipewire-0")).unwrap();
        Self { runtime, temp }
    }

    /// What the server left: files, and processes that run on one of its desktops (they
    /// have a private runtime directory below ours in their environment).
    pub fn leftovers(&self) -> Vec<String> {
        let mut found = Vec::new();
        for (dir, ignore) in [(self.runtime.path(), "pipewire-0"), (self.temp.path(), "")] {
            for entry in fs::read_dir(dir).unwrap().flatten() {
                if entry.file_name() != ignore {
                    found.push(entry.path().display().to_string());
                }
            }
        }
        let wanted = format!("XDG_RUNTIME_DIR={}/", self.runtime.path().display());
        for entry in fs::read_dir("/proc").unwrap().flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok())
            else {
                continue;
            };
            let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) else {
                continue;
            };
            let zombie = stat
                .rsplit_once(')')
                .and_then(|(_, after)| after.split_whitespace().next())
                == Some("Z");
            let Ok(environ) = fs::read(format!("/proc/{pid}/environ")) else {
                continue;
            };
            if !zombie
                && environ
                    .split(|b| *b == 0)
                    .any(|var| var.starts_with(wanted.as_bytes()))
            {
                found.push(format!("process {pid}"));
            }
        }
        found
    }

    pub fn wait_clean(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        loop {
            let left = self.leftovers();
            if left.is_empty() {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "still left after {timeout:?}: {left:#?}"
            );
            thread::sleep(Duration::from_millis(100));
        }
    }
}

impl Server {
    pub fn start(flavor: Flavor) -> Self {
        Self::start_with(flavor, None)
    }

    /// Starts the binary and, for the handshake flavor, shakes hands.
    pub fn start_with(flavor: Flavor, private: Option<&Private>) -> Self {
        Self::start_configured(flavor, &["serve"], |command| {
            if let Some(private) = private {
                command
                    .env("XDG_RUNTIME_DIR", private.runtime.path())
                    .env("TMPDIR", private.temp.path());
            }
        })
    }

    /// Starts the binary with `args` after letting `configure` set up its environment. The
    /// tests of live mode use it to give the server an environment that they built
    /// themselves, with nothing of the environment of the test.
    pub fn start_configured(
        flavor: Flavor,
        args: &[&str],
        configure: impl FnOnce(&mut Command),
    ) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gnome-desktop-mcp"));
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure(&mut command);
        let mut child = command.spawn().expect("start the server");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        let (tx, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                let item = match serde_json::from_str(&line) {
                    Ok(value) => Line::Message(value),
                    Err(_) => Line::Garbage(line),
                };
                if tx.send(item).is_err() {
                    return;
                }
            }
        });
        let log = Arc::new(Mutex::new(String::new()));
        let sink = log.clone();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let mut log = sink.lock().unwrap();
                log.push_str(&line);
                log.push('\n');
            }
        });

        let mut server = Self {
            child,
            stdin,
            lines,
            inbox: VecDeque::new(),
            stderr: log,
            flavor,
            next_id: 1,
        };
        if flavor == Flavor::Handshake {
            let reply = server.request(
                "initialize",
                json!({
                    "protocolVersion": flavor.version(),
                    "capabilities": {},
                    "clientInfo": {"name": "e2e", "version": "0"},
                }),
            );
            assert_eq!(
                reply["result"]["protocolVersion"],
                flavor.version(),
                "{reply}"
            );
            server.notify("notifications/initialized", json!({}));
        }
        server
    }

    /// What the server wrote to stderr so far.
    pub fn log(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    /// The `params` of a request, with the metadata a stateless client sends every time.
    fn with_meta(&self, params: Value) -> Value {
        if self.flavor != Flavor::Stateless {
            return params;
        }
        let mut params = params;
        params["_meta"] = json!({
            "io.modelcontextprotocol/protocolVersion": self.flavor.version(),
            "io.modelcontextprotocol/clientCapabilities": {},
            "io.modelcontextprotocol/clientInfo": {"name": "e2e", "version": "0"},
        });
        params
    }

    fn write(&mut self, message: &Value) {
        let stdin = self.stdin.as_mut().expect("stdin is open");
        let mut line = message.to_string();
        line.push('\n');
        stdin
            .write_all(line.as_bytes())
            .and_then(|()| stdin.flush())
            .unwrap_or_else(|e| panic!("could not write to the server: {e}\n{}", self.log()));
    }

    pub fn notify(&mut self, method: &str, params: Value) {
        let params = if method == "notifications/initialized" {
            params
        } else {
            self.with_meta(params)
        };
        self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// Sends a request and returns its id. Initialization has no `_meta`.
    pub fn send(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        let params = if method == "initialize" {
            params
        } else {
            self.with_meta(params)
        };
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        id
    }

    /// The next message from the server, or `None` after `timeout`.
    fn next(&mut self, timeout: Duration) -> Option<Value> {
        match self.lines.recv_timeout(timeout) {
            Ok(Line::Message(value)) => Some(value),
            Ok(Line::Garbage(line)) => {
                panic!("stdout carries a line that is not JSON: {line:?}")
            }
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => {
                panic!("the server closed its output\nstderr:\n{}", self.log())
            }
        }
    }

    /// The response to request `id`, or `None` if it does not come within `timeout`.
    pub fn response_within(&mut self, id: u64, timeout: Duration) -> Option<Value> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(at) = self.inbox.iter().position(|m| m["id"] == id) {
                return self.inbox.remove(at);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let message = self.next(left)?;
            self.inbox.push_back(message);
        }
    }

    pub fn response(&mut self, id: u64) -> Value {
        self.response_within(id, CALL_TIMEOUT)
            .unwrap_or_else(|| panic!("no response to request {id}\nstderr:\n{}", self.log()))
    }

    pub fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        self.response(id)
    }

    fn tool_result(&self, response: Value) -> ToolResult {
        let result = &response["result"];
        assert!(
            result.is_object(),
            "the response is a protocol error: {response}"
        );
        match self.flavor {
            Flavor::Stateless => assert_eq!(result["resultType"], "complete", "{response}"),
            Flavor::Handshake => {
                assert!(result.get("resultType").is_none(), "{response}");
            }
        }
        ToolResult {
            is_error: result["isError"].as_bool().unwrap_or(false),
            structured: result["structuredContent"].clone(),
            content: result["content"].as_array().cloned().unwrap_or_default(),
            raw: response,
        }
    }

    /// Calls a tool and waits for the result, which may be a failed one.
    pub fn call(&mut self, tool: &str, arguments: Value) -> ToolResult {
        let id = self.send_call(tool, arguments);
        self.result(id)
    }

    pub fn send_call(&mut self, tool: &str, arguments: Value) -> u64 {
        self.send("tools/call", json!({"name": tool, "arguments": arguments}))
    }

    pub fn result(&mut self, id: u64) -> ToolResult {
        let response = self.response(id);
        self.tool_result(response)
    }

    /// Like [`Self::result`], or `None` if the result does not come within `timeout`.
    pub fn result_within(&mut self, id: u64, timeout: Duration) -> Option<ToolResult> {
        let response = self.response_within(id, timeout)?;
        Some(self.tool_result(response))
    }

    /// Tells the server that the client gave up on a request.
    pub fn cancel(&mut self, id: u64) {
        self.notify(
            "notifications/cancelled",
            json!({"requestId": id, "reason": "the test gave up"}),
        );
    }

    /// Opens a desktop with the settings the tests want.
    pub fn open_desktop(&mut self) -> String {
        let result = self
            .call("desktop_open", json!({"env": {"LANG": "C.UTF-8"}}))
            .ok();
        result.structured["desktop_id"]
            .as_str()
            .expect("a desktop_id")
            .to_owned()
    }

    pub fn close_stdin(&mut self) {
        self.stdin = None;
    }

    pub fn terminate(&mut self) {
        let pid = rustix::process::Pid::from_raw(i32::try_from(self.child.id()).unwrap()).unwrap();
        rustix::process::kill_process(pid, rustix::process::Signal::TERM).unwrap();
    }

    /// Waits for the process to end and returns whether it ended well.
    pub fn wait_exit(&mut self, timeout: Duration) -> std::process::ExitStatus {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status;
            }
            assert!(
                Instant::now() < deadline,
                "the server did not exit within {timeout:?}\nstderr:\n{}",
                self.log()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Server {
    /// A test that failed halfway must not leave its server behind. Closing stdin lets the
    /// server close its desktops; the kill is only for one that hangs. The pid is the
    /// one this test started.
    fn drop(&mut self) {
        self.stdin = None;
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Polls until `check` returns something. Panics with `what` after `timeout`.
pub fn eventually<T>(what: &str, timeout: Duration, mut check: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(value) = check() {
            return value;
        }
        assert!(
            Instant::now() < deadline,
            "timed out after {timeout:?}: {what}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}
