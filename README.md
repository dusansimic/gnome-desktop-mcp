# gnome-desktop-mcp

> This is an independent project. It is not affiliated with, endorsed by, or sponsored by The GNOME Project or the GNOME Foundation in any way.

An MCP server that lets an AI agent use a GNOME desktop: move the pointer, click, type, take screenshots and record the screen.

It has two modes:

- **Isolated** (default). The agent gets its own headless desktop. It never takes your mouse or keyboard, and it cannot see your windows.
- **Live** (opt-in). The agent acts on your real desktop, the one you look at now. You must start the server with `--allow-live` and install a helper extension. Read [Live mode](#live-mode) before you use it.

## Status

Early development. The MCP server (`gnome-desktop-mcp serve`) works over stdio. The agent can launch apps, move the pointer, click, drag, scroll, type, press keys, wait for windows, elements or a still screen, find widgets through accessibility (AT-SPI), take screenshots and record the screen to WebM files. Recipes (timed steps in YAML) work from the CLI and as tools. Integration and end-to-end tests check all of this, including live mode, against a real headless GNOME Shell that the tests start themselves.

Live mode on a real desktop has not been checked by a person yet. [docs/manual-checks.md](docs/manual-checks.md) lists what to check by hand.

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

## Install a release

Each release has a binary for Linux on x86_64. The packages in [Requirements](#requirements) are still necessary.

1. Pick a tag on the [releases page](https://github.com/dusansimic/gnome-desktop-mcp/releases). Releases with `alpha`, `beta` or `rc` in the tag are pre-releases.
2. Download, check and install the binary. Set `tag` to the tag you picked:

   ```
   tag=v0.1.0-alpha.1
   name=gnome-desktop-mcp_${tag}_linux_amd64
   url=https://github.com/dusansimic/gnome-desktop-mcp/releases/download/$tag
   curl -fLO "$url/$name.tar.gz" -fLO "$url/checksums.txt"
   sha256sum -c --ignore-missing checksums.txt
   tar -xzf "$name.tar.gz"
   install -Dm755 "$name/gnome-desktop-mcp" ~/.local/bin/gnome-desktop-mcp
   ```

3. Optional: prove that the file came from the release workflow of this repository. This needs the `gh` tool.

   ```
   gh attestation verify "$name.tar.gz" -R dusansimic/gnome-desktop-mcp
   ```

Make sure `~/.local/bin` is on your `PATH`. Then check the machine with `gnome-desktop-mcp doctor`. The maintainer steps for a new release are in [docs/releasing.md](docs/releasing.md).

## Install from source

```
git clone <this repository>
cd gnome-desktop-mcp
cargo install --path .
```

This puts `gnome-desktop-mcp` in `~/.cargo/bin`. Make sure that folder is on your `PATH`. For a build in the project folder only, run `cargo build --release` (or `just build` for a debug build of everything).

Then check the machine:

```
gnome-desktop-mcp doctor
```

## Quick start: an isolated desktop

1. Add the server to your MCP client. For Claude Code:

   ```
   claude mcp add gnome -- gnome-desktop-mcp serve
   ```

2. Ask the agent to open a desktop and do something, for example: "Open a desktop, start GNOME Text Editor, type a short note and show me a screenshot."
3. The agent calls `desktop_open`, `app_launch`, `type_text` and `screenshot`. Nothing appears on your screen.

## Connect an agent

Put the binary on your `PATH`, then add it to your MCP client. The Claude Code command is above.

Any MCP client that can start a stdio server works. The server speaks protocol 2026-07-28 (no handshake) and 2025-11-25 (`initialize`), with the same tools for both. Logs go to stderr; set `RUST_LOG=debug` to see more. The server never logs typed text.

Every tool except `desktop_open` and the recipe tools takes the `desktop_id` that `desktop_open` returned. You can have at most four desktops open. They close when the server exits (end of input, SIGTERM or SIGINT), and the server removes all their processes and files.

| Tool | What it does |
| --- | --- |
| `desktop_open` | Start a private headless desktop (size, scale, env, keyboard layouts, notifications), or attach to your real desktop with `mode: "live"` (only if the server has `--allow-live`). |
| `desktop_status` | Monitors, windows, pointer and recordings. |
| `desktop_close` | Close the desktop. Lists recording files that nobody collected. A live desktop is only let go: your session, apps and windows stay. |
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

See [docs/recipes.md](docs/recipes.md). A recipe is a YAML file with timed steps. It calls the same code as the tools, and writes a folder with `result.json`, screenshots and a recording. Run one without an agent:

```
gnome-desktop-mcp validate examples/text-editor.yaml
gnome-desktop-mcp run examples/text-editor.yaml --var message=Hello --out /tmp/run-1
```

`run` prints one line for each step to stderr and the result to stdout. It exits with 0 (passed), 1 (failed), 2 (invalid recipe or usage), 130 (Ctrl+C) or 143 (SIGTERM). While a recipe runs on a desktop, the tools that act on it return `desktop_busy`. **A recipe can start any program as your user. Run only recipes that you trust.** A recipe can ask for your real desktop with `desktop: { mode: live }`. That works only if the server or the CLI command has `--allow-live`. See [docs/recipes.md](docs/recipes.md) for the format, the timing rules, the results and a systemd timer.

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

## Live mode

Live mode lets the agent act on **your real desktop**: the GNOME session you are logged in to. It sees every window, document, browser tab and logged-in account on that screen. It can click and type in all of them, and it can read and replace your clipboard. **Use it only when you accept that.**

### Risks

- The agent acts as you. A click or a key press can send mail, delete files or pay a bill.
- Screenshots show everything on the screen, also private content. They go to the agent and to the model behind it.
- Text on the screen can contain instructions for the agent (for example on a web page). A live desktop makes such an attack more dangerous. Watch what the agent does.
- The agent and you use the same pointer and keyboard. If you move the mouse while the agent works, the clicks can miss. Let the agent work, and do not touch the input devices.
- You can always stop it: press the stop button in the screen-sharing indicator in the top bar of GNOME, or lock the screen.

### Steps

1. Install the helper extension. It runs in GNOME Shell and tells the server where the pointer and the windows are.

   ```
   gnome-desktop-mcp extension install
   ```

   The command prints what it changed. On Wayland, GNOME Shell reads the list of extensions only when it starts. **Log out and log in again.** Then check:

   ```
   gnome-desktop-mcp extension status
   gnome-desktop-mcp doctor
   ```

2. Start the server with the flag. For Claude Code:

   ```
   claude mcp add gnome-live -- gnome-desktop-mcp serve --allow-live
   ```

   Without `--allow-live`, `desktop_open` with `mode: "live"` returns the error `live_not_allowed`. The agent cannot turn the flag on.

3. Ask the agent to open the live desktop: `desktop_open` with `{"mode": "live"}`. Live mode takes no `size`, `scale`, `env`, `layouts` or `notifications`. These only make sense for a new desktop, and the call fails if you give them. GNOME asks nothing and shows a screen-sharing indicator in the top bar while the agent is attached.

4. When you are done, ask the agent to call `desktop_close`, or press stop in the top bar.

### What live mode does and does not do

- **One live desktop at a time** for each session (`live_already_open`).
- **Close lets go.** `desktop_close` ends the link only. Your session, windows and apps stay. Apps that the agent started with `app_launch` keep running. There is no watchdog for them. Their logs are in `~/.local/state/gnome-desktop-mcp/live-<id>/`.
- **Nothing in your settings changes.** The server does not write gsettings or dconf, does not touch hot corners, and does not turn accessibility on. It closes the Activities overview only if the overview is open.
- **Stop is final.** If you press stop in the top bar, or the Shell ends the share for another reason, the desktop is marked closed. Calls fail with `desktop_closed`. The server never reconnects. The agent must call `desktop_open` again, and it should ask you first. A running recipe ends with `desktop_closed`.
- **Locked screen.** While the screen is locked, GNOME refuses all remote input. `desktop_open` and later calls return `desktop_locked`. The server never tries to unlock.
- **Accessibility.** `ui_find` and element conditions need GNOME accessibility. If it is off, they return `accessibility_off`. Screenshots, pointer and keys still work. Turn it on yourself in Settings, Accessibility (and restart apps), if you want widget search.
- **Monitors.** The server follows scales, offsets, rotation and layout mode of your monitors. If you plug a monitor in or out or change a scale or the layout while a desktop is open, calls that aim fail with `monitors_changed`. Close and open the desktop again.
- **Clipboard.** `type_text` with `method: paste` needs the clipboard. The server saves what is there (all formats, up to 64 MiB), pastes, and puts it back. If it cannot save it all, it refuses with `clipboard_would_be_lost` before it changes anything. With `auto`, live mode never pastes on its own: if a character has no key it returns `key_unavailable`. A call that is cancelled after the paste key still waits (at most 5 s, 2 s on a close) until the app has read the text. See "Known limits of live mode" for what is left on the clipboard when the live desktop closes.
- **Typing starts at once.** Live mode does not send a "warm-up" key press before it types, because that would be a visible input on your desktop. If the first character of a text is lost on your keyboard, tell us (see the manual checks).
- **Keyboard layout.** Typing uses the keys of your current layout. Characters that no key makes (for example Cyrillic on a Latin layout) need paste.

### Security note about the helper extension

The extension exports a D-Bus interface (`dev.dusansimic.GnomeDesktopMcp`) on your session bus. **On a live session, every program that runs as you can call it.** A program can read the pointer position, the list of windows (titles, app ids, positions), the current input source, hide the overview and activate any window. It cannot type or click. Every program that runs as you can already do much on a session. Still, install the extension only if you want live mode, and remove it when you do not need it:

```
gnome-desktop-mcp extension uninstall
```

The command disables the extension and removes only its own folder, `~/.local/share/gnome-shell/extensions/gnome-desktop-mcp@dusansimic.dev`. Isolated desktops do not need the extension and never load it from your home.

## Doctor

```
gnome-desktop-mcp doctor
gnome-desktop-mcp doctor --json
```

It prints one line per check (`ok`, `warn` or `fail`, with a hint on how to fix it) and exits with 1 if a required check fails. The `live:` checks only read. They look at your session bus, the Shell, the helper extension and accessibility. They give `ok`, `warn` or info, and never make `doctor` fail, because only live mode needs them.

## Troubleshooting

Start with `gnome-desktop-mcp doctor`. It tells you what is missing.

| You see | What to do |
| --- | --- |
| `startup_failed` on an isolated desktop | Read the log lines in the message. Run `doctor`. Common causes: no PipeWire, no logind, a missing package. |
| `live_not_allowed` | Live mode is off. Restart the server with `serve --allow-live`, only if you want it. |
| `startup_failed` on live, "helper extension" | Run `gnome-desktop-mcp extension install`, log out and log in. Check with `extension status`. |
| `desktop_locked` | Unlock the screen. Call `desktop_close`, then `desktop_open` again. |
| `desktop_closed` on live | You pressed stop, or the screen was locked. Open the desktop again, if you want that. |
| `monitors_changed` | The monitor layout changed. Close and open the desktop. |
| `accessibility_off` | Turn on Settings, Accessibility (a restart of apps may be needed). `ui_find` needs it. |
| `clipboard_would_be_lost` | The clipboard holds data that cannot be saved. Copy something small, or type with keys (`method: keys`). |
| `live_already_open` | Another live desktop is open for this session. Close it first. |
| A click lands in the wrong place | Take a new screenshot and use its `shot_id`. Run `desktop_status` to see the monitors. |
| The extension does not load after install | On Wayland, log out and log in. Run `extension status`. Check that extensions are not switched off in GNOME. |
| `extension install` says the folder belongs to someone else | The tool never overwrites a folder that it did not make. Look at the folder named in the message. |

## Development and tests

```
just lint              # rustfmt, clippy, cargo-deny, shellcheck if installed
just test-unit         # pure logic, no desktop needed
just test-integration  # starts a real headless GNOME Shell
just test-e2e          # runs the built binary over stdio, with real desktops
just test-timing       # how exact is the clock of recipes (100 presses, 100 ms apart); needs a quiet machine
just ci                # everything, inside a Fedora 44 container (podman or docker)
just release-check TAG # check a release tag and show its notes (see docs/releasing.md)
```

The desktop tests start their own private desktop and never touch your session bus. Tests of live mode start a headless Shell of their own and attach to that. A guard in the test support (`tests/common/live_guard.rs`) refuses to run when the target bus or runtime folder is the one the test process inherited, or lies directly in `/run/user/<uid>`. Do not run live mode against your real session in a test. The list of tools and their schemas is kept in `src/mcp/tools.snapshot.json`; after a change on purpose, run `UPDATE_SNAPSHOT=1 cargo test --lib mcp::tools` and review the diff. They fail, and do not skip, when GNOME is missing. Inside a container, run them through `ci/with-services.sh`.

## Known limits of widget search

- Only GTK 4 apps were checked (the fixture and GNOME Text Editor). Other toolkits may report positions in other ways.
- The `rect` of a GTK 4 widget can include the margin of the widget. Its centre is right, so clicks land in the middle.
- GTK 4 gives the items of a popover menu no accessible name. Find them by role (`menu item`), in the order of the menu, and use their ids.
- If two windows of one app have the same title and the same size, the position of their elements is not known (`no_rect: "ambiguous_window"`). The tools do not guess.
- An app that runs in a sandbox with another process id (Flatpak) is not matched to its windows.

## Known limits of live mode

- Live mode was tested only on a headless Shell. Lock screen detection (`ScreenShield`), the stop button, fractional scales on real GPUs and the first typed characters on real keyboards are for a person to check: see [docs/manual-checks.md](docs/manual-checks.md).
- Clipboard after a paste, measured on GNOME 50 (Mutter 50.6). The server puts your clipboard back after each paste, in all formats. While the live desktop is open, you can paste any of them. When the live desktop closes, the server's copy goes away, and GNOME Shell keeps only one format of it. The server waits (at most one second) until GNOME Shell has that copy. So after the close:
  - Text is still there, if it is up to 4 MiB.
  - A picture is still there, byte for byte, as one format (for example `image/png`). Mutter keeps pictures up to 200 MiB.
  - Other formats are lost. In a test, a clipboard with text and HTML had only the text after the close. File lists and other data are lost in the same way.
  - An empty clipboard stays empty. The pasted text is not left on it.
  - The clipboard then belongs to GNOME Shell and not to the program that had copied it. Pasting works as before.
- Wayland shares the clipboard from the program that owns it. A program that watches the clipboard can see the short time when the server pastes.
- The helper extension supports GNOME 50 only.

## Licence

BSD 2-Clause. See [LICENSE](LICENSE).
