# gnome-desktop-mcp

> This is an independent project. It is not affiliated with, endorsed by, or sponsored by The GNOME Project or the GNOME Foundation in any way.

An MCP server that lets an AI agent use a GNOME desktop: move the pointer, click, type, take screenshots and record the screen. By default the agent gets its own isolated headless desktop, so it never takes over your mouse.

## Status

Early development. The `doctor` command works. The library can start an isolated headless GNOME desktop, drive it with pointer, keyboard, typing and paste input, take screenshots (whole monitor, window or region, with a wait for the screen to settle) and record a monitor to a WebM file with sample frames. All of this is checked by integration tests. The MCP server is not usable yet.

## Requirements

- GNOME 50 on Wayland (other versions give a warning from `doctor`).
- Fedora package names:

  ```
  sudo dnf install gnome-shell dbus-daemon at-spi2-core pipewire wireplumber \
      pipewire-gstreamer gstreamer1-plugins-base gstreamer1-plugins-good
  ```

- A running PipeWire and `org.freedesktop.login1` (logind) on the system bus. Containers usually lack logind; `ci/with-services.sh` shows how to mock it.
- To build: Rust (edition 2024) and the GStreamer 1.x development files, which the capture code links (Fedora: `sudo dnf install gstreamer1-devel gstreamer1-plugins-base-devel`, plus `pkgconf-pkg-config` and a C compiler). `just` and `cargo-deny` are needed for the project recipes.
- To run the tests: `ffprobe` and `ffmpeg` (Fedora: `ffmpeg-free`), which check the recorded files.

Recordings go to `~/Videos/gnome-desktop-mcp/` (the Videos folder of the user who runs the program) unless a path is given. The file is never overwritten.

## Build

```
cargo build --release
```

or `just build` for a debug build of everything.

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
just test-e2e          # runs the built binary
just ci                # everything, inside a Fedora 44 container (podman or docker)
```

The desktop tests start their own private desktop and never touch your session bus. They fail, and do not skip, when GNOME is missing. Inside a container, run them through `ci/with-services.sh`.

## Planned

- Your real desktop as an opt-in (live mode)
- The MCP server over stdio
- Finding widgets through accessibility (AT-SPI)
- Timed recipes in YAML

## Licence

BSD 2-Clause. See [LICENSE](LICENSE).
