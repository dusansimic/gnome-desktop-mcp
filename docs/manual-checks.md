# Manual checks

Some things cannot run in a test. A headless GNOME Shell has no lock screen, no real keyboard, no real monitors and no helper extension in your home folder. Do this list by hand before you trust live mode, and again before a release. It takes about 15 minutes.

You need a real GNOME 50 session on Wayland, a build of this program on your `PATH` (`cargo install --path .`) and an MCP client such as Claude Code. A second monitor is good to have, but the checks work without it.

**Do the checks in a session where a wrong click does no harm.** Close mail, banking and chat. The agent acts as you.

Each step says what to run, what you must see, and how to undo it.

## 1. Install the helper extension (2 min)

1. Run `gnome-desktop-mcp extension status`.
   - Expect: the extension is not installed. The command lists what it looked at.
2. Run `gnome-desktop-mcp extension install`.
   - Expect: it prints the folder `~/.local/share/gnome-shell/extensions/gnome-desktop-mcp@dusansimic.dev` and the files it wrote. It tells you to log out and log in.
3. Run `gnome-desktop-mcp extension install` again.
   - Expect: it says that nothing changed.
4. **Log out and log in.** Wayland reads the list of extensions only at login.
5. Run `gnome-desktop-mcp extension status`.
   - Expect: installed, enabled and running, with the same version.
- Undo: step 10 removes it.

## 2. Doctor (1 min)

1. Run `gnome-desktop-mcp doctor`.
   - Expect: no line with `fail`. The four `live:` lines (`live:session`, `live:shell`, `live:extension`, `live:accessibility`) are `ok`. If `live:accessibility` says `warn`, accessibility is off. That is fine for most checks here, but `ui_find` will not work (see step 8).
   - The command changes nothing.

## 3. Open live mode (2 min)

1. Add the server with the flag: `claude mcp add gnome-live -- gnome-desktop-mcp serve --allow-live`. Start a new Claude Code session.
2. Ask the agent to call `desktop_open` with mode `live`.
   - Expect: it works. The top bar of GNOME shows the screen-sharing indicator with a stop button. Your windows do not move. Nothing in Settings changes.
   - If the Activities overview was open, it closes. If it was not open, it stays closed.
3. Ask for `desktop_status`.
   - Expect: your real monitors with their real sizes and scales, and your open windows.
4. Ask for `desktop_open` with mode `live` a second time.
   - Expect: the error `live_already_open`.
5. Remove the flag (`claude mcp remove gnome-live`, then add the server without `--allow-live`) and ask for `desktop_open` with mode `live`.
   - Expect: the error `live_not_allowed`. Add the flag again for the next steps.
- Undo: `desktop_close`. The indicator goes away. Your session and apps stay.

## 4. Pointer and clicks at 100%, 125% and 150% (3 min)

Do this for each scale you can set. Open Settings, Displays, and change the scale of the screen. (You change it by hand. The program never does.) Close the live desktop (`desktop_close`) and open it again after each change.

1. Open a window with a big button, for example GNOME Calculator.
2. Ask the agent to take a screenshot, and then to click the "7" key by its position in the screenshot (`shot_id`).
   - Expect: the Calculator shows 7.
3. Ask the agent to move the pointer to the four corners of the screen, one after the other.
   - Expect: the pointer is in the corner each time. Look at it. A shift of more than 2 pixels is a failure.
4. Change the scale while the live desktop is open. Ask for `pointer_move`.
   - Expect: the error `monitors_changed`. Close and open the desktop to continue.
- Undo: set the scale back in Settings.

## 5. Second monitor (2 min)

Skip if you have one monitor.

1. Put the second monitor left of, right of or above the first one, in Settings, Displays.
2. Open a live desktop. Ask for `desktop_status`.
   - Expect: both monitors, with the positions that Settings shows.
3. Move a window to the second monitor. Ask the agent to click a button in it, and to take a screenshot of that monitor (`monitor: 1`).
   - Expect: the click works. The screenshot shows the second monitor.
4. Plug the second monitor out (or turn it off) while the desktop is open. Ask for a click.
   - Expect: the error `monitors_changed`.
- Undo: plug it in again.

## 6. Typing with your layouts, and the first characters (2 min)

Live mode does not send a warm-up key press before it types. Check that no character is lost at the start.

1. Open GNOME Text Editor with an empty document. Make sure the Serbian Latin layout (`rs-latin`) is active.
2. Ask the agent to type `Čokolada, šećer, žumance, đak, ćevapi` with `type_text`. Do this five times, in a new line each time.
   - Expect: the text is complete each time. **Look at the first character of every line.** A missing first character is a failure. Write it down.
3. Switch to the Serbian Cyrillic layout and type `Ђак у школи`.
   - Expect: the text is complete.
4. Ask for `type_text` with a character that no key of the layout makes (for example `€` on a layout without it) and the default method.
   - Expect: the error `key_unavailable`. Nothing is pasted. With `method: paste` it works.

## 7. Clipboard (5 min)

1. Copy a few words of text. Ask the agent to type a line with `method: paste`.
   - Expect: the line appears. Paste in another place by hand: your few words are there.
2. Copy an image (in Files, copy a picture file, or in an image viewer, copy the image). Ask for a paste of text again.
   - Expect: the text appears. Paste the image by hand into a document that takes images: it is still there.
3. Copy a few words of text. Ask the agent to type a line with `method: paste`. Close the live desktop at once (`desktop_close`).
   - Expect: paste by hand in another place. Your few words are there. (The server waits until GNOME Shell has a copy, so no race.)
4. Copy text and, with it, something rich: select a formatted paragraph in a web page and copy it. Ask for a paste of text, then close the live desktop. Paste by hand into a rich text editor.
   - Expect: the text is there. The formatting (HTML) is **lost**. This is a known limit: GNOME Shell keeps one format when a program goes away. Write down what you saw.
5. Copy an image, ask for a paste of text, close the live desktop. Paste the image by hand.
   - Expect: the image is there. Write down if it looks the same.
6. Clear the clipboard if you can (for example, restart the session). Ask for a paste of text, then close the live desktop. Paste by hand.
   - Expect: nothing is pasted. The text that the agent pasted is **not** on the clipboard. If it is, that is a failure. Write it down.

## 8. Accessibility (1 min)

1. With accessibility on, ask for `ui_find` with `role: "push button"` in the Calculator window.
   - Expect: buttons with positions.
2. Turn accessibility off by hand: `gsettings get org.gnome.desktop.interface toolkit-accessibility` shows the value now (write it down), and `gsettings set org.gnome.desktop.interface toolkit-accessibility false` turns it off. Close and open the live desktop. Ask for `ui_find`.
   - Expect: the error `accessibility_off`, and a warning in the result of `desktop_open`. Screenshots and clicks still work.
3. Read the setting again.
   - Expect: still `false`. The server never turns it on.
- Undo: `gsettings set org.gnome.desktop.interface toolkit-accessibility <the value you wrote down>`.

## 9. Stop and lock (2 min)

1. With a live desktop open, press the stop button in the top bar.
   - Expect: the indicator goes away. The next call returns `desktop_closed`. The server does not reconnect: wait 10 seconds, call again, and see the same error.
2. Open a new live desktop. Lock the screen (Super+L). Wait 2 seconds. Ask the agent for a click.
   - Expect: the error `desktop_locked`. Nothing moves, and the server does not try to unlock.
3. Unlock. Ask for a click on the same desktop.
   - Expect: the error `desktop_closed`. GNOME closes the share when the screen locks, and the server does not reconnect. Call `desktop_close`, then `desktop_open` with mode `live`. It works.
4. Lock the screen. Ask for `desktop_open` with mode `live`.
   - Expect: the error `desktop_locked`.
- Undo: unlock the screen.

## 10. Uninstall (1 min)

1. Run `gnome-desktop-mcp extension uninstall`.
   - Expect: it says it disabled the extension and removed `~/.local/share/gnome-shell/extensions/gnome-desktop-mcp@dusansimic.dev`. It touches nothing else.
2. Run `ls ~/.local/share/gnome-shell/extensions/`.
   - Expect: your other extensions are still there.
3. Run `gnome-desktop-mcp extension uninstall` again.
   - Expect: it says that nothing changed.
4. Log out and log in. Run `gnome-desktop-mcp doctor`.
   - Expect: `live:extension` warns that the extension is missing.

## Other checks

- **Flatpak apps.** Check whether a Flatpak app starts on the private bus of an isolated desktop, and write down the result.
- **Fractional scale.** Automated tests cover fractional scales on a headless Shell (125%, 150%, about 167%, mixed scales, rotation, the physical layout mode). Check clicks on a physical monitor at 125% and 150%, as in step 4.
- **Clipboard after a paste in isolated mode.** After a paste with an empty clipboard, the clipboard is empty again (measured with a GTK 4 application). The pasted text is not left on it. Check what other toolkits (Qt, Electron) do.

## Write down

For every step that did not give the expected result, write the step number, what you saw, and the output of `gnome-desktop-mcp doctor`. Logs of a live desktop are in `~/.local/state/gnome-desktop-mcp/live-<id>/`.
