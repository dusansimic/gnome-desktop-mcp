// Test only. It runs in the headless Shell of a test, never in a session of a user.
//
// It does to remote access sessions what the Shell does itself in two cases:
// - StopHandles: the stop button of the top bar. It calls stop() on every remote access
//   handle that appeared after the extension was enabled. Mutter then closes the session
//   and sends `Closed`.
// - Inhibit: the lock screen. Mutter closes all sessions and refuses new ones until
//   Uninhibit is called.
import Gio from 'gi://Gio';
import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';

const NAME = 'dev.dusansimic.GdmTestCloser';
const PATH = '/dev/dusansimic/GdmTestCloser';
const INTERFACE = `
<node>
  <interface name="${NAME}">
    <method name="StopHandles">
      <arg type="u" direction="out" name="stopped"/>
    </method>
    <method name="HandleCount">
      <arg type="u" direction="out" name="seen"/>
    </method>
    <method name="Inhibit"/>
    <method name="Uninhibit"/>
  </interface>
</node>`;

export default class TestCloser extends Extension {
    enable() {
        this._controller = global.backend.get_remote_access_controller();
        this._handles = new Set();
        this._seen = 0;
        this._inhibited = false;
        this._newHandle = this._controller.connect('new-handle', (_controller, handle) => {
            this._seen += 1;
            this._handles.add(handle);
            handle.connect('stopped', () => this._handles.delete(handle));
        });
        this._dbus = Gio.DBusExportedObject.wrapJSObject(INTERFACE, this);
        this._dbus.export(Gio.DBus.session, PATH);
        this._owner = Gio.bus_own_name_on_connection(Gio.DBus.session, NAME,
            Gio.BusNameOwnerFlags.NONE, null, null);
    }

    disable() {
        Gio.bus_unown_name(this._owner);
        this._dbus.unexport();
        this._controller.disconnect(this._newHandle);
        if (this._inhibited)
            this._controller.uninhibit_remote_access();
    }

    StopHandles() {
        const handles = [...this._handles];
        for (const handle of handles)
            handle.stop();
        return handles.length;
    }

    HandleCount() {
        return this._seen;
    }

    Inhibit() {
        if (this._inhibited)
            return;
        this._inhibited = true;
        this._controller.inhibit_remote_access();
    }

    Uninhibit() {
        if (!this._inhibited)
            return;
        this._inhibited = false;
        this._controller.uninhibit_remote_access();
    }
}
