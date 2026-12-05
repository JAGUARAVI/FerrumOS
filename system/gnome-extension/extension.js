import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';

import {Extension} from 'resource:///org/gnome/shell/extensions/extension.js';
import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as MessageTray from 'resource:///org/gnome/shell/ui/messageTray.js';

const IFACE = `
<node>
  <interface name="org.ferrum.GnomeTest">
    <method name="Ping"><arg type="s" direction="out" name="version"/></method>
    <method name="State"><arg type="s" direction="out" name="json"/></method>
    <method name="ActivateApp"><arg type="s" direction="in" name="app_id"/><arg type="b" direction="out" name="ok"/></method>
    <method name="Eval"><arg type="s" direction="in" name="code"/><arg type="s" direction="out" name="json"/></method>
    <method name="LaunchSettings">
      <arg type="s" direction="in" name="panel"/>
      <arg type="b" direction="out" name="ok"/>
    </method>
    <method name="ShowOverview"/>
    <method name="ShowApps"/>
    <method name="HideOverview"/>
    <method name="Workspace"><arg type="i" direction="in" name="index"/></method>
  </interface>
</node>`;

function safe(fn, fallback) { try { return fn(); } catch (e) { return fallback; } }

function windowJson(w, i) {
    const r = safe(() => w.get_frame_rect(), null);
    return {
        index: i,
        title: safe(() => w.get_title(), ''),
        wm_class: safe(() => w.get_wm_class(), ''),
        maximized: safe(() => w.get_maximized() !== 0, false),
        workspace: safe(() => (w.get_workspace() ? w.get_workspace().index() : -1), -1),
        frame: r ? [r.x, r.y, r.width, r.height] : null,
    };
}

function windows() {
    return global.display.get_tab_list(Meta.TabList.NORMAL_ALL, null)
        .filter(w => w.get_window_type() === Meta.WindowType.NORMAL ||
                     w.get_window_type() === Meta.WindowType.DIALOG);
}

function state(extension) {
    let banner = false;
    let ncount = 0;
    try {
        banner = (Main.messageTray._bannerBin?.visible ?? false) &&
                 (Main.messageTray._banner != null);
        if (Main.messageTray.getSources)
            Main.messageTray.getSources().forEach(s => {
                ncount += (s.notifications ?? []).length;
            });
    } catch (e) {
        banner = false;
    }
    return {
        extension: extension.metadata.uuid,
        extension_state: extension.state,
        unsafe_mode: safe(() => global.context.unsafe_mode, false),
        overview_visible: safe(() => Main.overview.visible, false),
        app_grid_active: safe(
            () => Main.overview._overview?.controls?.appDisplay?.active, false),
        n_workspaces: safe(() => global.workspace_manager.get_n_workspaces(), 0),
        active_workspace: safe(
            () => global.workspace_manager.get_active_workspace_index(), -1),
        n_windows: windows().length,
        focus_window: safe(
            () => global.display.get_focus_window()?.get_title() ?? '', ''),
        banner_visible: banner,
        n_notifications: ncount,
        screen: [global.screen_width, global.screen_height],
        apps: safe(() => Shell.AppSystem.get_default().get_installed()
            .map(a => a.get_id()).filter(id => id !== null), []),
        windows: windows().map(windowJson),
    };
}

export default class FerrumGnomeTestExtension extends Extension {
    enable() {
        global.context.unsafe_mode = true;
        console.log(`FERRUM-GNOME-TEST enable uuid=${this.metadata.uuid} unsafe=${global.context.unsafe_mode}`);
        const self = this;
        const impl = {
            Ping() { return GLib.Variant.new('(s)', ['ferrum-gnome-test 1']); },
            State() { return GLib.Variant.new('(s)', [JSON.stringify(state(self))]); },
            ActivateApp(appId) {
                const app = Shell.AppSystem.get_default().lookup_app(appId);
                if (!app) return GLib.Variant.new('(b)', [false]);
                app.open_new_window(0);
                return GLib.Variant.new('(b)', [true]);
            },
            Eval(code) {
                /* Same shape as org.gnome.Shell.Eval: plain eval of the
                 * statement list, whose completion value is the result.  The
                 * module imports Meta/Shell/Gio/GLib/Main, so the evaluated
                 * code sees the same names the shell's Looking Glass does. */
                global.context.unsafe_mode = true;
                try {
                    const r = eval(code);
                    return GLib.Variant.new('(s)', [JSON.stringify(r ?? null)]);
                } catch (e) {
                    return GLib.Variant.new('(s)',
                        [JSON.stringify({error: `${e}`})]);
                }
            },
            LaunchSettings(panel) {
                /* The packaged Settings app; the panel name is the
                 * gnome-control-center panel id (e.g. "system"). */
                const argv = ['/disk/bin/gnome-control-center'];
                if (panel)
                    argv.push(panel);
                try {
                    const launcher = new Gio.SubprocessLauncher({
                        flags: Gio.SubprocessFlags.NONE,
                    });
                    launcher.spawnv(argv);
                    return GLib.Variant.new('(b)', [true]);
                } catch (e) {
                    logError(e, 'LaunchSettings');
                    return GLib.Variant.new('(b)', [false]);
                }
            },
            ShowOverview() { Main.overview.show(); },
            ShowApps() { Main.overview.showApps(); },
            HideOverview() { Main.overview.hide(); },
            Workspace(i) {
                const ws = global.workspace_manager.get_workspace_by_index(i);
                if (ws) ws.activate(global.get_current_time());
            },
        };
        const node = Gio.DBusNodeInfo.new_for_xml(IFACE);
        this._exported = Gio.DBusExportedObject.wrapJSObject(
            node.interfaces[0], impl);
        const bus = Gio.bus_get_sync(Gio.BusType.SESSION, null);
        this._exported.export(bus, '/org/ferrum/GnomeTest');
        this._bus = bus;
        this._nameId = Gio.bus_own_name_on_connection(
            bus, 'org.ferrum.GnomeTest', Gio.BusNameOwnerFlags.NONE, null, null);
        console.log('FERRUM-GNOME-TEST bus name=org.ferrum.GnomeTest');
    }

    disable() {
        global.context.unsafe_mode = false;
        if (this._nameId) {
            Gio.bus_unown_name(this._nameId);
            this._nameId = 0;
        }
        if (this._exported) {
            this._exported.unexport();
            this._exported = null;
        }
        this._bus = null;
        console.log(`FERRUM-GNOME-TEST disable uuid=${this.metadata.uuid}`);
    }
}
