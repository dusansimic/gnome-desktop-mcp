// Helper for gnome-desktop-mcp. It only reads state and activates windows.
import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as Keyboard from 'resource:///org/gnome/shell/ui/status/keyboard.js';

const NAME = 'dev.dusansimic.GnomeDesktopMcp';
const PATH = '/dev/dusansimic/GnomeDesktopMcp';
const INTERFACE = `
<node>
  <interface name="${NAME}">
    <method name="GetPointer">
      <arg type="i" direction="out" name="x"/>
      <arg type="i" direction="out" name="y"/>
      <arg type="u" direction="out" name="modifiers"/>
    </method>
    <method name="ListWindows">
      <arg type="s" direction="out" name="json"/>
    </method>
    <method name="ActivateWindow">
      <arg type="t" direction="in" name="id"/>
      <arg type="b" direction="out" name="found"/>
    </method>
    <method name="HideOverview">
      <arg type="b" direction="out" name="hidden"/>
    </method>
    <method name="WaitFrame">
      <arg type="b" direction="out" name="painted"/>
    </method>
    <method name="GetInputSource">
      <arg type="s" direction="out" name="xkb_id"/>
    </method>
  </interface>
</node>`;

const rect = r => [r.x, r.y, r.width, r.height];

export default class HelperExtension extends Extension {
    enable() {
        this._dbus = Gio.DBusExportedObject.wrapJSObject(INTERFACE, this);
        this._dbus.export(Gio.DBus.session, PATH);
        this._owner = Gio.bus_own_name_on_connection(Gio.DBus.session, NAME,
            Gio.BusNameOwnerFlags.NONE, null, null);
    }

    disable() {
        Gio.bus_unown_name(this._owner);
        this._dbus.unexport();
        this._dbus = null;
    }

    GetPointer() {
        return global.get_pointer();
    }

    ListWindows() {
        const focus = global.display.focus_window;
        return JSON.stringify(global.get_window_actors().map(actor => {
            const w = actor.meta_window;
            return {
                id: w.get_id(),
                title: w.get_title() ?? '',
                app_id: w.get_gtk_application_id() ?? w.get_wm_class() ?? '',
                pid: w.get_pid(),
                focused: w === focus,
                monitor: w.get_monitor(),
                frame: rect(w.get_frame_rect()),
                buffer: rect(w.get_buffer_rect()),
            };
        }));
    }

    ActivateWindow(id) {
        const actor = global.get_window_actors().find(a => a.meta_window.get_id() === id);
        if (!actor)
            return false;
        Main.activateWindow(actor.meta_window);
        return true;
    }

    HideOverview() {
        Main.overview.hide();
        return true;
    }

    // Mutter works out which window is under the pointer while it paints, so input sent
    // before the next frame can still go to the previous window.
    WaitFrameAsync(_params, invocation) {
        let finished = false;
        const done = (painted, timedOut) => {
            if (finished)
                return;
            finished = true;
            global.stage.disconnect(handler);
            if (!timedOut)
                GLib.source_remove(timer);
            invocation.return_value(new GLib.Variant('(b)', [painted]));
        };
        const handler = global.stage.connect('after-paint', () => done(true));
        const timer = GLib.timeout_add(GLib.PRIORITY_DEFAULT, 500, () => {
            done(false, true);
            return GLib.SOURCE_REMOVE;
        });
        global.stage.queue_redraw();
    }

    GetInputSource() {
        const source = Keyboard.getInputSourceManager().currentSource;
        if (!source)
            throw new Error('no input source is active');
        return source.xkbId;
    }
}
