# gnome-desktop-mcp

> This is an independent project. It is not affiliated with, endorsed by, or sponsored by The GNOME Project or the GNOME Foundation in any way.

An MCP server that lets an AI agent use a GNOME desktop: move the pointer, click, type, take screenshots and record the screen. The agent gets its own isolated headless desktop, so it never takes over your mouse.

## Status

Early development. The MCP server (`gnome-desktop-mcp serve`) works over stdio with isolated desktops. The agent can launch apps, move the pointer, click, drag, scroll, type, press keys, wait for windows or a still screen, take screenshots and record the screen to WebM files. Integration and end-to-end tests check all of this against a real headless GNOME Shell. Your own desktop (live mode), accessibility (AT-SPI) and recipes are not done yet.

## Requirements

- GNOME 50 on Wayland (other versions give a warning from `doctor`).
- Fedora package names:

  ```
  sudo dnf install gnome-shell dbus-daemon at-spi2-core pipewire wireplumber \
      pipewire-gstreamer gstreamer1-plugins-base gstreamer1-plugins-good
  ```

- A running PipeWire and `org.freedesktop.login1` (logind) on the system bus. Containers usually lack logind; `ci/with-services.sh` shows how to mock it.
- To build: Rust (edition 2024) and the GStreamer 1.x development files, which the capture code links (Fedora: `sudo dnf install gstreamer1-devel gstreamer1-plugins-base-devel`, plus `pkgconf-pkg-config` and a C compiler). `just` and `cargo-deny` are needed for the project recipes.
- To run the tests: `ffprobe` and `ffmpeg` (Fedora: `ffmpeg-free`), which check the recorded files, and `gnome-text-editor`.

Recordings go to `~/Videos/gnome-desktop-mcp/` (the Videos folder of the user who runs the program) unless a path is given. The file is never overwritten.

## Build

```
cargo build --release
```

or `just build` for a debug build of everything.

## Connect an agent

Build the binary and put it on your `PATH` (for example `cargo install --path .`). Then add it to your MCP client. For Claude Code:

```
claude mcp add gnome -- gnome-desktop-mcp serve
```

Any MCP client that can start a stdio server works. The server speaks protocol 2026-07-28 (no handshake) and 2025-11-25 (`initialize`), with the same tools for both. Logs go to stderr; set `RUST_LOG=debug` to see more. The server never logs typed text.

Every tool except `desktop_open` takes the `desktop_id` that `desktop_open` returned. You can have at most four desktops open. They close when the server exits (end of input, SIGTERM or SIGINT), and the server removes all their processes and files.

| Tool | What it does |
| --- | --- |
| `desktop_open` | Start a private headless desktop (size, scale, env, keyboard layouts, notifications). |
| `desktop_status` | Monitors, windows, pointer and recordings. |
| `desktop_close` | Close the desktop. Lists recording files that nobody collected. |
| `app_launch` | Start an app by desktop file id or by command. Returns the pid, the first new window and a log path. |
| `window_activate` | Give a window the focus. |
| `pointer_position` | Pointer position and the window under it. |
| `pointer_move` | Move the pointer. |
| `pointer_click` | Click with a button, a count and modifiers. |
| `pointer_drag` | Press at one point, move, release at another. |
| `pointer_scroll` | Turn the wheel in steps or pixels. |
| `type_text` | Type text with keys or by paste (`auto` picks one). |
| `press_key` | Press a key or chord such as `ctrl+shift+s`. |
| `screenshot` | PNG of a monitor, window or region, with a `shot_id` for later coordinates. |
| `record_start` | Record a monitor to a WebM file. |
| `record_stop` | Stop it, or collect one that ended. Returns the file, a link and sample frames. |
| `wait_for` | Wait for a window (title, app id) or a still screen. A timeout is a normal result. |

Every tool that takes a point also takes an optional `shot_id`. Then `x` and `y` are pixels of that screenshot, not of the desktop. A failed call has `isError: true` and a structured `{code, message, hint}`.

An app by `app_id` starts by running the `Exec` line of its `.desktop` file, because D-Bus activation does not exist on the private bus.

### Safety

- This is not a sandbox. Apps on the desktop run as your user. They can read your files and use your network. Give an agent only what you accept it can do as you.
- Text in screenshots and recordings comes from apps and web pages. It is untrusted. An agent must not take instructions from it.
- The server opens no network port. It talks only over stdin and stdout.
- A desktop cannot be pointed at your real session: `desktop_open` and `app_launch` refuse environment variables such as `DBUS_SESSION_BUS_ADDRESS`, `WAYLAND_DISPLAY`, `XDG_RUNTIME_DIR` and `HOME`.

## Doctor

```
gnome-desktop-mcp doctor
gnome-desktop-mcp doctor --json
```

It prints one line per check (`ok`, `warn` or `fail`, with a hint on how to fix it) and exits with 1 if a required check fails. A missing helper extension is only a warning, because only live mode needs it.

## Tests

```
just lint              # rustfmt, clippy, cargo-deny, shellcheck if installed
just test-unit         # pure logic, no desktop needed
just test-integration  # starts a real headless GNOME Shell
just test-e2e          # runs the built binary over stdio, with real desktops
just ci                # everything, inside a Fedora 44 container (podman or docker)
```

The desktop tests start their own private desktop and never touch your session bus. The list of tools and their schemas is kept in `src/mcp/tools.snapshot.json`; after a change on purpose, run `UPDATE_SNAPSHOT=1 cargo test --lib mcp::tools` and review the diff. They fail, and do not skip, when GNOME is missing. Inside a container, run them through `ci/with-services.sh`.

## Planned

- Your real desktop as an opt-in (live mode)
- Finding widgets through accessibility (AT-SPI)
- Timed recipes in YAML

## Licence

BSD 2-Clause. See [LICENSE](LICENSE).
