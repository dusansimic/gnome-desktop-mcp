# gnome-desktop-mcp

> This is an independent project. It is not affiliated with, endorsed by, or sponsored by The GNOME Project or the GNOME Foundation in any way.

An MCP server that lets an AI agent use a GNOME desktop: move the pointer, click, type, take screenshots and record the screen. The agent gets its own isolated headless desktop, so it never takes over your mouse.

## Status

Early development. The MCP server (`gnome-desktop-mcp serve`) works over stdio with isolated desktops. The agent can launch apps, move the pointer, click, drag, scroll, type, press keys, wait for windows, elements or a still screen, find widgets through accessibility (AT-SPI), take screenshots and record the screen to WebM files. Integration and end-to-end tests check all of this against a real headless GNOME Shell. Recipes (timed steps in YAML) work from the CLI and as tools. Your own desktop (live mode) is not done yet.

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

Recordings go to `~/Videos/gnome-desktop-mcp/` (the Videos folder of the user who runs the program) unless a path is given. The file is never overwritten. A recipe run writes to a new folder in the same place.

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

Every tool except `desktop_open` and the recipe tools takes the `desktop_id` that `desktop_open` returned. You can have at most four desktops open. They close when the server exits (end of input, SIGTERM or SIGINT), and the server removes all their processes and files.

| Tool | What it does |
| --- | --- |
| `desktop_open` | Start a private headless desktop (size, scale, env, keyboard layouts, notifications). |
| `desktop_status` | Monitors, windows, pointer and recordings. |
| `desktop_close` | Close the desktop. Lists recording files that nobody collected. |
| `app_launch` | Start an app by desktop file id or by command. Returns the pid, the first new window and a log path. |
| `window_activate` | Give a window the focus. |
| `pointer_position` | Pointer position and the window under it. |
| `pointer_move` | Move the pointer to a point or to an element. |
| `pointer_click` | Click a point or the middle of an element, with a button, a count and modifiers. |
| `pointer_drag` | Press at one point or element, move, release at another. |
| `pointer_scroll` | Turn the wheel in steps or pixels, at a point or an element. |
| `type_text` | Type text with keys or by paste (`auto` picks one). |
| `press_key` | Press a key or chord such as `ctrl+shift+s`. |
| `screenshot` | PNG of a monitor, window or region, with a `shot_id` for later coordinates. |
| `record_start` | Record a monitor to a WebM file. |
| `record_stop` | Stop it, or collect one that ended. Returns the file, a link and sample frames. |
| `ui_find` | Find buttons, text fields, labels and menu items through accessibility. Filters: window, role, name, text. Gives ids, states and rectangles. |
| `wait_for` | Wait for one condition: a window (title, app id) or its end, a still screen, an element that shows or goes, or an element text. A timeout is a normal result. |
| `recipe_validate` | Check a recipe (file or text). Returns all problems, or the planned schedule. |
| `recipe_run` | Start a recipe on its own desktop, or on `desktop_id`. Returns a `run_id` at once. |
| `recipe_status` | Steps done, files and result of a run. `wait` (up to 25 s) waits for the end. A failed run has a screenshot. |
| `recipe_cancel` | Stop a run. Returns when it has ended and no key or button is held. |

Every tool that takes a point also takes an optional `shot_id`. Then `x` and `y` are pixels of that screenshot, not of the desktop. A failed call has `isError: true` and a structured `{code, message, hint}`.

### Recipes

A recipe is a YAML file with timed steps. It calls the same code as the tools, and writes a folder with `result.json`, screenshots and a recording. Run one without an agent:

```
gnome-desktop-mcp validate examples/text-editor.yaml
gnome-desktop-mcp run examples/text-editor.yaml --var message=Hello --out /tmp/run-1
```

`run` prints one line for each step to stderr and the result to stdout. It exits with 0 (passed), 1 (failed), 2 (invalid recipe or usage), 130 (Ctrl+C) or 143 (SIGTERM). While a recipe runs on a desktop, the tools that act on it return `desktop_busy`. **A recipe can start any program as your user. Run only recipes that you trust.** See [docs/recipes.md](docs/recipes.md) for the format, the timing rules, the results and a systemd timer.

### Finding widgets

`ui_find` reads the accessibility tree of the desktop. It uses the private accessibility bus of that desktop only, and never the bus of your session. A search has these filters, and it needs at least one:

- `window_id`: only this window and the menus and popovers that belong to it.
- `role`: the role names that AT-SPI uses. `push button` and `button` are the same. Examples: `button`, `toggle button`, `check box`, `text`, `password text`, `label`, `menu item`, `list item`.
- `name`: part of the accessible name, ignoring case.
- `text`: part of the text of a field or label, ignoring case.

Only elements that show are listed, unless `include_hidden` is set. Each result has an `id`, the `role`, `name`, `text` (cut to 200 characters), `states`, the `window_id` and a `rect` with its `center`, in logical desktop pixels. The text of a password field is never read: the result has `text_hidden: true`. If the position of an element is not known, the result has `no_rect` with the reason, and no `rect`.

An `id` is valid while the element exists. The tools that aim the pointer take an `element` instead of `x` and `y`: an id, or filters (`window_id`, `role`, `name`, `text`). The server looks the element up again just before it acts, so a window that moved is no problem. These errors can come back:

| Code | Meaning |
| --- | --- |
| `element_not_found` | Nothing matches. |
| `element_ambiguous` | More than one element matches. The message lists a few. Add a filter or use an id. |
| `element_gone` | The element of this id does not exist any more. |
| `element_not_clickable` | The element does not show, its position is not known, its centre is outside every monitor, or another window covers it. |

Every search has limits: a depth, a number of nodes, a number of results (`limit`, 20 by default, with `truncated: true` if there are more), a time for each app (3 s) and a time for the whole call (5 s). An app that does not answer is named in `timed_out`. The other apps are still searched. A search of a small app takes about 20 to 100 ms.

Names and texts come from apps. They are untrusted content, and an agent must not take instructions from them.

An app by `app_id` starts by running the `Exec` line of its `.desktop` file, because D-Bus activation does not exist on the private bus.

### Safety

- This is not a sandbox. Apps on the desktop run as your user. They can read your files and use your network. Give an agent only what you accept it can do as you.
- Text in screenshots and recordings, and the names and texts that `ui_find` returns, come from apps and web pages. They are untrusted. An agent must not take instructions from them.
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
just test-timing       # how exact is the clock of recipes (100 presses, 100 ms apart); needs a quiet machine
just ci                # everything, inside a Fedora 44 container (podman or docker)
```

The desktop tests start their own private desktop and never touch your session bus. The list of tools and their schemas is kept in `src/mcp/tools.snapshot.json`; after a change on purpose, run `UPDATE_SNAPSHOT=1 cargo test --lib mcp::tools` and review the diff. They fail, and do not skip, when GNOME is missing. Inside a container, run them through `ci/with-services.sh`.

## Known limits of widget search

- Only GTK 4 apps were checked (the fixture and GNOME Text Editor). Other toolkits may report positions in other ways.
- The `rect` of a GTK 4 widget can include the margin of the widget. Its centre is right, so clicks land in the middle.
- GTK 4 gives the items of a popover menu no accessible name. Find them by role (`menu item`), in the order of the menu, and use their ids.
- If two windows of one app have the same title and the same size, the position of their elements is not known (`no_rect: "ambiguous_window"`). The tools do not guess.
- An app that runs in a sandbox with another process id (Flatpak) is not matched to its windows.

## Planned

- Your real desktop as an opt-in (live mode)

## Licence

BSD 2-Clause. See [LICENSE](LICENSE).
