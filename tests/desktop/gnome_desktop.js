/*
 * gnome-desktop.js: an in-process GNOME Shell automation module.
 *
 * GNOME Shell 46 has a hidden `--automation-script FILE` option (src/main.c
 * passes the file URI to `global.automationScript`, and js/ui/main.js imports
 * it and calls `init()` after the shell has started).  Its own performance
 * test suite uses exactly this hook.  FerrumOS packages this file so the
 * desktop gate can:
 *
 *   1. turn on the shell's development "unsafe mode" (the same state the
 *      Looking Glass debug flag sets), which is what makes
 *      org.gnome.Shell.Eval available to a non-allowlisted caller.  The gate
 *      then drives real shell state (overview, app grid, workspaces) through
 *      the documented D-Bus interface instead of faking pixels;
 *   2. expose a small private control surface on the session bus
 *      (org.ferrum.GnomeTest /org/ferrum/GnomeTest) with methods that report
 *      facts only the shell itself knows: window actor geometry, the real
 *      window list, overview and app-grid visibility, workspace count and
 *      index, and notification banner state.
 *
 * This is a test-only helper, not a desktop feature: it is installed by the
 * `ferrum-gnome` package because the gate has to prove the packaged session,
 * and it is inert unless gnome-launch is told to load it.
 */

import Gio from 'gi://Gio';
import GLib from 'gi://GLib';
import Meta from 'gi://Meta';
import Shell from 'gi://Shell';

import * as Main from 'resource:///org/gnome/shell/ui/main.js';
import * as MessageTray from 'resource:///org/gnome/shell/ui/messageTray.js';

const IFACE = `
<node>
  <interface name="org.ferrum.GnomeTest">
    <method name="Ping">
      <arg type="s" direction="out" name="version"/>
    </method>
    <method name="State">
      <arg type="s" direction="out" name="json"/>
    </method>
    <method name="ActivateApp">
      <arg type="s" direction="in" name="app_id"/>
      <arg type="b" direction="out" name="ok"/>
    </method>
    <method name="Eval">
      <arg type="s" direction="in" name="code"/>
      <arg type="s" direction="out" name="json"/>
    </method>
    <method name="ShowOverview"/>
    <method name="ShowApps"/>
    <method name="HideOverview"/>
    <method name="ActivateWindow">
      <arg type="u" direction="in" name="index"/>
    </method>
    <method name="WindowGeometry">
      <arg type="u" direction="in" name="index"/>
      <arg type="s" direction="out" name="json"/>
    </method>
    <method name="Workspace">
      <arg type="i" direction="in" name="index"/>
    </method>
  </interface>
</node>`;

function safe(fn, fallback) {
    try {
        return fn();
    } catch (e) {
        return fallback;
    }
}

function windowJson(w, i) {
    const r = safe(() => w.get_frame_rect(), null);
    const c = safe(() => w.get_buffer_rect(), null);
    const ws = safe(() => w.get_workspace(), null);
    return {
        index: i,
        id: safe(() => w.get_id(), 0),
        title: safe(() => w.get_title(), ''),
        wm_class: safe(() => w.get_wm_class(), ''),
        gtk_app_id: safe(() => w.get_gtk_application_id() ?? '', ''),
        maximized: safe(() => w.get_maximized() !== 0, false),
        fullscreen: safe(() => w.is_fullscreen(), false),
        focused: safe(() => w.has_focus(), false),
        mapped: safe(() => w.is_mapped(), false),
        workspace: safe(() => (ws ? ws.index() : -1), -1),
        frame: r ? [r.x, r.y, r.width, r.height] : null,
        buffer: c ? [c.x, c.y, c.width, c.height] : null,
    };
}

function windows() {
    return global.display.get_tab_list(Meta.TabList.NORMAL_ALL, null)
        .filter(w => w.get_window_type() === Meta.WindowType.NORMAL ||
                     w.get_window_type() === Meta.WindowType.DIALOG);
}

function state() {
    const wsMgr = global.workspace_manager;
    const nWorkspaces = safe(
        () => wsMgr.get_n_workspaces(), 0);
    const activeWs = safe(
        () => wsMgr.get_active_workspace_index(), -1);
    let banner = false;
    let bannerCount = 0;
    try {
        // The tray's visible banner widget is _bannerBin (the message
        // container); _banner is the current Notification wrapper.
        banner = (Main.messageTray._bannerBin?.visible ?? false) &&
                 (Main.messageTray._banner != null);
        if (Main.messageTray.getSources)
            Main.messageTray.getSources().forEach(s => {
                bannerCount += (s.notifications ?? []).length;
            });
    } catch (e) {
        banner = false;
    }
    return {
        unsafe_mode: safe(() => global.context.unsafe_mode, false),
        overview_visible: safe(() => Main.overview.visible, false),
        overview_showing: safe(() => Main.overview.showing, false),
        app_grid_active: safe(
            () => Main.overview._overview?.controls?.appDisplay?.active, false),
        n_workspaces: nWorkspaces,
        active_workspace: activeWs,
        n_windows: windows().length,
        focus_window: safe(
            () => global.display.get_focus_window()?.get_title() ?? '', ''),
        banner_visible: banner,
        n_notifications: bannerCount,
        apps: safe(() => Shell.AppSystem.get_default().get_installed()
            .map(a => a.get_id()).filter(id => id !== null), []),
        screen: [global.screen_width, global.screen_height],
        windows: windows().map(windowJson),
        monitors: safe(() => global.backend.get_monitor_manager()
            .get_monitors().length, 0),
    };
}

export function init() {
    global.context.unsafe_mode = true;
    console.log(`FERRUM-GNOME-TEST init unsafe=${global.context.unsafe_mode}`);

    const impl = {
        Ping() {
            return GLib.Variant.new_string('ferrum-gnome-test 1');
        },
        State() {
            return GLib.Variant.new_string(JSON.stringify(state()));
        },
        ShowOverview() {
            Main.overview.show();
        },
        ShowApps() {
            Main.overview.showApps();
        },
        HideOverview() {
            Main.overview.hide();
        },
        ActivateApp(appId) {
            const app = Shell.AppSystem.get_default().lookup_app(appId);
            if (!app)
                return GLib.Variant.new_boolean(false);
            app.open_new_window(0);
            return GLib.Variant.new_boolean(true);
        },
        Eval(code) {
            /* The same async-eval shape org.gnome.Shell.Eval uses, so the
             * gate can drive Meta.Window calls without a separate DBus
             * sender allowlist. */
            try {
                const AsyncFunction = async function () {}.constructor;
                const result = new AsyncFunction(code)();
                return GLib.Variant.new_string(JSON.stringify(result ?? null));
            } catch (e) {
                return GLib.Variant.new_string(
                    JSON.stringify({error: `${e}`}));
            }
        },
        ActivateWindow(index) {
            const list = windows();
            const w = list[index];
            if (w)
                Main.activateWindow(w);
        },
        WindowGeometry(index) {
            const list = windows();
            const w = list[index];
            return GLib.Variant.new_string(
                JSON.stringify(w ? windowJson(w, index) : null));
        },
        Workspace(index) {
            const ws = global.workspace_manager.get_workspace_by_index(index);
            if (ws)
                ws.activate(global.get_current_time());
        },
    };
    const node = Gio.DBusNodeInfo.new_for_xml(IFACE);
    const exported = Gio.DBusExportedObject.wrapJSObject(node.interfaces[0], impl);
    const onBus = Gio.bus_get_sync(Gio.BusType.SESSION, null);
    exported.export(onBus, '/org/ferrum/GnomeTest');
    const id = Gio.bus_own_name_on_connection(
        onBus, 'org.ferrum.GnomeTest', Gio.BusNameOwnerFlags.NONE, null, null);
    console.log(`FERRUM-GNOME-TEST bus name=org.ferrum.GnomeTest id=${id}`);
}
