#!/usr/bin/env python3
"""GTK 4 fixture app for desktop tests.

Every event it receives is appended to the file named by GDM_FIXTURE_LOG as one
JSON object per line, flushed at once, so tests can assert on what really arrived.

Optional environment, for the tests of accessibility and widget search:

- GDM_FIXTURE_TITLE: the window title (default "GDM Fixture").
- GDM_FIXTURE_STALL_MS: block the main loop for this long in the click handler of the
  button, before anything changes. It stands for an app (or a slow machine) that answers
  late, so a screenshot must not be taken while the app has not drawn the result yet.
- GDM_FIXTURE_PASTE_STALL_MS: block the main loop for this long when Ctrl+V arrives, before the
  window handles it. It stands for an app that is busy when a paste comes, so it reads the
  clipboard late.
- GDM_FIXTURE_COPY_STALL_MS: block the main loop for this long when the app has copied
  something, before Mutter hears of it. It stands for a copy that reaches Mutter late.
- GDM_FIXTURE_APP_ID: the application id (default dev.dusansimic.GnomeDesktopMcpFixture). Two
  fixtures with the same id are one app: the second one only opens windows in the first.
- GDM_FIXTURE_WINDOWS: how many windows to open, all with that title (default 1).
- GDM_FIXTURE_COPY_IMAGE=1: the app puts a small picture on the clipboard when F9 is
  pressed in its window (as image/png and other image types). Every "clipboard" event lists the formats on offer.
- GDM_FIXTURE_COPY_HTML=1: the app puts the text "rich" and the same text as HTML on the
  clipboard when F8 is pressed in its window.
- GDM_FIXTURE_EXTRAS=1: a row with a password field, a check button, a popover menu and
  a popover with a button, and a button that makes a label appear and disappear.
"""

import json
import os
import struct
import sys
import time
import zlib

import gi

gi.require_version("Gtk", "4.0")
gi.require_version("Gdk", "4.0")
gi.require_version("Graphene", "1.0")
from gi.repository import Gdk, Gio, GLib, Graphene, Gtk

APP_ID = os.environ.get("GDM_FIXTURE_APP_ID", "dev.dusansimic.GnomeDesktopMcpFixture")
TITLE = os.environ.get("GDM_FIXTURE_TITLE", "GDM Fixture")
EXTRAS = os.environ.get("GDM_FIXTURE_EXTRAS") == "1"
COPY_IMAGE = os.environ.get("GDM_FIXTURE_COPY_IMAGE") == "1"
COPY_HTML = os.environ.get("GDM_FIXTURE_COPY_HTML") == "1"
PASSWORD = "s3cret-pa55word"

# The indicator is red until the button was pressed an odd number of times, then green.
# Screenshot tests look at its pixels.
CSS = b"""
#indicator { background-color: rgb(220, 30, 30); }
#indicator.on { background-color: rgb(30, 200, 30); }
"""


def _mime_types(formats):
    """The mime types on offer."""
    return sorted(formats.get_mime_types() or [])


def _picture():
    """A 16x16 picture in two colours, as the bytes of a PNG file."""
    width = height = 16
    rows = b""
    for y in range(height):
        row = b"".join(
            bytes((200, 40, 40) if (x + y) % 2 else (40, 40, 200)) for x in range(width)
        )
        rows += b"\x00" + row

    def chunk(kind, data):
        body = kind + data
        return struct.pack(">I", len(data)) + body + struct.pack(">I", zlib.crc32(body))

    header = struct.pack(">IIBBBBB", width, height, 8, 2, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(rows))
        + chunk(b"IEND", b"")
    )


class EventLog:
    def __init__(self, path):
        self._file = open(path, "a", buffering=1, encoding="utf-8")  # noqa: SIM115

    def write(self, kind, **fields):
        record = {"t": time.monotonic(), "event": kind, **fields}
        self._file.write(json.dumps(record, ensure_ascii=False) + "\n")
        self._file.flush()
        os.fsync(self._file.fileno())


class Window(Gtk.ApplicationWindow):
    def __init__(self, app, log):
        super().__init__(application=app, title=TITLE)
        self.log = log
        self.set_default_size(640, 480)

        box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
        for side in ("top", "bottom", "start", "end"):
            getattr(box, f"set_margin_{side}")(8)
        self.set_child(box)

        self.label = Gtk.Label(label="idle")
        self.label.set_name("status-label")
        box.append(self.label)

        self.button = Gtk.Button(label="Press me")
        self.button.set_name("action-button")
        self.button.connect("clicked", self.on_button_clicked)
        self.clicks = 0
        box.append(self.button)
        self._add_click_logging(self.button, "button")
        self._build_picture_row(box)

        self.entry = Gtk.Entry()
        self.entry.set_name("text-entry")
        self.entry.set_placeholder_text("Type here")
        self.entry.connect(
            "changed",
            lambda e: self.log.write("text", widget="entry", text=e.get_text()),
        )
        box.append(self.entry)

        self.textview = Gtk.TextView()
        self.textview.set_name("text-view")
        self.textview.set_wrap_mode(Gtk.WrapMode.WORD_CHAR)
        self.textview.get_buffer().connect("changed", self.on_buffer_changed)
        frame = Gtk.ScrolledWindow(vexpand=True, min_content_height=80)
        frame.set_child(self.textview)
        box.append(frame)

        self._add_key_logging(self)
        self._add_press_logging(self)
        clipboard = self.get_display().get_clipboard()
        clipboard.connect("changed", self._on_clipboard_changed)
        if COPY_IMAGE:
            # Mutter takes a selection only with the serial of a key press, so the picture
            # goes on the clipboard when F9 is pressed in the window.
            self._picture_copied = False
        self._build_drag_area(box)
        self._build_scroll_area(box)
        self._widgets = {
            "button": self.button,
            "indicator": self.indicator,
            "animation": self.animation,
            "animate-toggle": self.animate_toggle,
            "entry": self.entry,
            "textview": self.textview,
            "drag-source": self.drag_source,
            "drop-target": self.drop_label,
            "scroll-area": self.scrolled,
        }
        if EXTRAS:
            self._build_extras(box)
        self._last_bounds = None
        self.add_tick_callback(self._report_when_laid_out)

    def _on_clipboard_changed(self, clipboard):
        self.log.write(
            "clipboard",
            local=clipboard.is_local(),
            formats=_mime_types(clipboard.get_formats()),
        )
        if clipboard.is_local():
            # The request to Mutter is written, but it is sent only when the main loop goes on.
            time.sleep(int(os.environ.get("GDM_FIXTURE_COPY_STALL_MS", "0")) / 1000)
            GLib.idle_add(self._log_copied, _mime_types(clipboard.get_formats()))

    def _log_copied(self, formats):
        """Logs "copied" when Mutter has the copy, which is later than the GTK signal."""
        self.get_display().sync()
        self.log.write("copied", local=True, formats=formats)
        return GLib.SOURCE_REMOVE

    def _copy_picture(self):
        if COPY_IMAGE and not self._picture_copied:
            self._picture_copied = True
            self.get_display().get_clipboard().set_content(
                Gdk.ContentProvider.new_for_bytes(
                    "image/png", GLib.Bytes.new(_picture())
                )
            )

    def _copy_html(self):
        if COPY_HTML:
            self.get_display().get_clipboard().set_content(
                Gdk.ContentProvider.new_union(
                    [
                        Gdk.ContentProvider.new_for_bytes(
                            "text/plain;charset=utf-8", GLib.Bytes.new(b"rich")
                        ),
                        Gdk.ContentProvider.new_for_bytes(
                            "text/html", GLib.Bytes.new(b"<b>rich</b>")
                        ),
                    ]
                )
            )

    def _report_when_laid_out(self, _widget, _clock):
        """Logs where every widget is, relative to the window, whenever that changes.

        compute_bounds is not used: for a button it returned a box 34x10 px larger than the
        widget, so the centre it gives is not where a click lands on the widget.
        """
        if self.button.get_width() == 0:
            return GLib.SOURCE_CONTINUE
        bounds = {}
        for name, widget in self._widgets.items():
            ok, origin = widget.compute_point(self, Graphene.Point().init(0, 0))
            if ok:
                bounds[name] = [
                    origin.x,
                    origin.y,
                    widget.get_width(),
                    widget.get_height(),
                ]
        if bounds != self._last_bounds:
            self._last_bounds = bounds
            self.log.write(
                "layout", bounds=bounds, size=[self.get_width(), self.get_height()]
            )
        return GLib.SOURCE_CONTINUE

    def on_button_clicked(self, _button):
        stall = int(os.environ.get("GDM_FIXTURE_STALL_MS", "0"))
        if stall:
            time.sleep(stall / 1000)
        self.clicks += 1
        self.label.set_text(f"clicked {self.clicks}")
        if self.clicks % 2:
            self.indicator.add_css_class("on")
        else:
            self.indicator.remove_css_class("on")
        self.log.write("clicked", count=self.clicks)

    def on_buffer_changed(self, buffer):
        text = buffer.get_text(buffer.get_start_iter(), buffer.get_end_iter(), True)
        self.log.write("text", widget="textview", text=text)

    def _add_press_logging(self, window):
        """Logs every press with window coordinates, to see where a click really landed."""
        gesture = Gtk.GestureClick(button=0)
        gesture.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
        gesture.connect(
            "pressed",
            lambda g, n, x, y: self.log.write("press", x=x, y=y, count=n),
        )
        window.add_controller(gesture)

    def _add_click_logging(self, widget, name):
        gesture = Gtk.GestureClick(button=0)  # 0 = any button
        # Widgets such as buttons claim the sequence; capture still sees every release.
        gesture.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
        gesture.connect(
            "pressed",
            lambda g, n, x, y: self.log.write(
                "click", widget=name, button=g.get_current_button(), count=n, x=x, y=y
            ),
        )
        gesture.connect(
            "released",
            lambda g, n, x, y: self.log.write(
                "release", widget=name, button=g.get_current_button(), x=x, y=y
            ),
        )
        widget.add_controller(gesture)

    def _add_key_logging(self, widget):
        keys = Gtk.EventControllerKey()
        keys.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
        keys.connect(
            "key-pressed",
            lambda c, keyval, keycode, state: (
                self.log.write(
                    "key",
                    keyval=keyval,
                    name=Gdk.keyval_name(keyval),
                    keycode=keycode,
                    state=int(state),
                )
                or (keyval == Gdk.KEY_F9 and self._copy_picture())
                or (keyval == Gdk.KEY_F8 and self._copy_html())
                or self._stall_on_paste(keyval, state)
                or False
            ),
        )
        widget.add_controller(keys)

    def _stall_on_paste(self, keyval, state):
        """Stands for an app that is busy when Ctrl+V arrives. Never handles the key."""
        stall = int(os.environ.get("GDM_FIXTURE_PASTE_STALL_MS", "0"))
        if (
            stall
            and keyval in (Gdk.KEY_v, Gdk.KEY_V)
            and state & Gdk.ModifierType.CONTROL_MASK
        ):
            time.sleep(stall / 1000)
        return False

    def _build_picture_row(self, box):
        """Widgets for screenshot tests: a colour that a click flips, and an animation."""
        provider = Gtk.CssProvider()
        provider.load_from_data(CSS)
        Gtk.StyleContext.add_provider_for_display(
            self.get_display(), provider, Gtk.STYLE_PROVIDER_PRIORITY_APPLICATION
        )
        row = Gtk.Box(spacing=8)

        self.indicator = Gtk.Box()
        self.indicator.set_name("indicator")
        self.indicator.set_size_request(120, 40)
        row.append(self.indicator)

        # Repaints on every frame while the toggle is on, so the screen never goes still.
        self.animation = Gtk.DrawingArea()
        self.animation.set_name("animation")
        self.animation.set_size_request(120, 40)
        self.animation.set_draw_func(self._draw_animation)
        row.append(self.animation)

        self.animate_toggle = Gtk.ToggleButton(label="Animate")
        self.animate_toggle.set_name("animate-toggle")
        self.animate_toggle.connect(
            "toggled",
            lambda t: self.log.write("animation", active=t.get_active()),
        )
        row.append(self.animate_toggle)
        self.add_tick_callback(self._animate)
        box.append(row)

    def _animate(self, _widget, _clock):
        if self.animate_toggle.get_active():
            self.animation.queue_draw()
        return GLib.SOURCE_CONTINUE

    def _draw_animation(self, _area, cr, width, height):
        phase = (time.monotonic() * 2) % 1.0 if self.animate_toggle.get_active() else 0
        cr.set_source_rgb(phase, 0.2, 1.0 - phase)
        cr.rectangle(0, 0, width, height)
        cr.fill()

    def _build_drag_area(self, box):
        row = Gtk.Box(spacing=8, homogeneous=True)
        row.set_size_request(-1, 70)

        source = self.drag_source = Gtk.Label(label="drag source")
        source.set_name("drag-source")
        source.add_css_class("card")
        drag = Gtk.DragSource(actions=Gdk.DragAction.COPY)
        drag.connect(
            "prepare",
            lambda s, x, y: Gdk.ContentProvider.new_for_value("fixture-payload"),
        )
        drag.connect(
            "drag-begin",
            lambda s, d: self.log.write("drag-begin", widget="drag-source"),
        )
        drag.connect(
            "drag-end",
            lambda s, d, deleted: self.log.write(
                "drag-end", widget="drag-source", deleted=deleted
            ),
        )
        source.add_controller(drag)

        self.drop_label = Gtk.Label(label="drop here")
        self.drop_label.set_name("drop-target")
        self.drop_label.add_css_class("card")
        drop = Gtk.DropTarget.new(str, Gdk.DragAction.COPY)
        drop.connect("drop", self.on_drop)
        self.drop_label.add_controller(drop)

        row.append(source)
        row.append(self.drop_label)
        box.append(row)

    def on_drop(self, _target, value, x, y):
        self.drop_label.set_text(f"dropped {value}")
        self.log.write("drop", widget="drop-target", value=value, x=x, y=y)
        return True

    def _build_extras(self, box):
        """Widgets for accessibility tests, only built when GDM_FIXTURE_EXTRAS is set."""
        row = Gtk.Box(spacing=8)

        self.password = Gtk.PasswordEntry(show_peek_icon=False)
        self.password.set_name("password-entry")
        self.password.set_text(PASSWORD)
        row.append(self.password)

        self.hidden_entry = Gtk.Entry(visibility=False)
        self.hidden_entry.set_name("hidden-entry")
        self.hidden_entry.set_text(PASSWORD)
        row.append(self.hidden_entry)

        check = Gtk.CheckButton(label="Check me")
        check.set_name("check-button")
        check.connect(
            "toggled", lambda c: self.log.write("check", active=c.get_active())
        )
        row.append(check)
        box.append(row)

        row = Gtk.Box(spacing=8)
        # A popover menu is built from a model; its items are surfaces of their own.
        model = Gio.Menu()
        model.append("First item", "win.first")
        model.append("Second item", "win.second")
        for name in ("first", "second"):
            action = Gio.SimpleAction.new(name, None)
            action.connect("activate", self._on_menu_item, name)
            self.add_action(action)
        self.menu_button = Gtk.MenuButton(label="Menu", menu_model=model)
        self.menu_button.set_name("menu-button")
        row.append(self.menu_button)

        popover = Gtk.Popover()
        inside = Gtk.Button(label="Inside popover")
        inside.set_name("popover-button")
        inside.connect(
            "clicked", lambda b: self.log.write("popover-click", widget="inside")
        )
        popover.set_child(inside)
        self.popover_button = Gtk.MenuButton(label="Popover", popover=popover)
        self.popover_button.set_name("popover-toggle")
        row.append(self.popover_button)

        # Makes a label appear after a moment, and removes it again a while later.
        self.spawn_button = Gtk.Button(label="Spawn label")
        self.spawn_button.set_name("spawn-button")
        self.spawn_button.connect("clicked", self._on_spawn)
        row.append(self.spawn_button)
        self.spawn_box = Gtk.Box()
        row.append(self.spawn_box)
        box.append(row)
        self._widgets.update(
            {
                "password-entry": self.password,
                "hidden-entry": self.hidden_entry,
                "check-button": check,
                "menu-button": self.menu_button,
                "popover-toggle": self.popover_button,
                "spawn-button": self.spawn_button,
            }
        )

    def _on_menu_item(self, _action, _param, name):
        self.log.write("menu", item=name)
        self.label.set_text(f"menu {name}")

    def _on_spawn(self, _button):
        def show():
            label = Gtk.Label(label="Spawned label")
            label.set_name("spawned-label")
            self.spawn_box.append(label)
            self.log.write("spawn", shown=True)
            GLib.timeout_add(1500, hide, label)
            return GLib.SOURCE_REMOVE

        def hide(label):
            self.spawn_box.remove(label)
            self.log.write("spawn", shown=False)
            return GLib.SOURCE_REMOVE

        GLib.timeout_add(700, show)

    def _build_scroll_area(self, box):
        listbox = Gtk.ListBox()
        listbox.set_name("scroll-list")
        for i in range(100):
            listbox.append(Gtk.Label(label=f"row {i}", xalign=0))
        scrolled = self.scrolled = Gtk.ScrolledWindow(
            vexpand=True, min_content_height=100
        )
        scrolled.set_name("scroll-area")
        scrolled.set_child(listbox)

        scroll = Gtk.EventControllerScroll(
            flags=Gtk.EventControllerScrollFlags.BOTH_AXES
        )
        scroll.set_propagation_phase(Gtk.PropagationPhase.CAPTURE)
        scroll.connect(
            "scroll",
            lambda c, dx, dy: (
                self.log.write("scroll", widget="scroll-area", dx=dx, dy=dy) or False
            ),
        )
        scrolled.add_controller(scroll)
        box.append(scrolled)


class App(Gtk.Application):
    def __init__(self, log):
        super().__init__(application_id=APP_ID)
        self.log = log

    def do_activate(self):
        count = int(os.environ.get("GDM_FIXTURE_WINDOWS", "1"))
        for _ in range(count):
            Window(self, self.log).present()


def main():
    path = os.environ.get("GDM_FIXTURE_LOG")
    if not path:
        sys.exit("GDM_FIXTURE_LOG is not set")
    return App(EventLog(path)).run(sys.argv[:1])


if __name__ == "__main__":
    sys.exit(main())
