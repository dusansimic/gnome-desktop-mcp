# Manual checks

These cannot run headless, so check them by hand before a release.

- **Locked screen.** Lock the real session, then try to use live mode. The server must return a clear `desktop_locked` error. GNOME skips this block in headless mode, so no automated test can see it.
- **Top-bar stop button.** In live mode, stop sharing from the GNOME top bar. The server must stop at once and not reconnect without a new `desktop_open`.
- **HiDPI.** On a physical HiDPI screen, check that clicks land correctly at 100% and at 125% to 150% scale.
- **Second monitor.** Check clicks, screenshots and coordinates on a second physical monitor.
- **Extension install.** Install the helper extension, log out and in again (Wayland needs this), and check that live mode finds it. `doctor` should report it as installed.
- **Flatpak apps.** Check whether a Flatpak app starts on the private bus of an isolated desktop, and write down the result.
