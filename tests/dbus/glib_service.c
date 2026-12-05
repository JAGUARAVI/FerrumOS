/*
 * glib-service: a small real GLib/GDBus service used by
 * tests/dbus/dbus_glib_test.py.
 *
 * It is started by the FerrumOS native broker from
 * /etc/dbus-1/system-services/org.ferrum.GlibService.service on the first
 * method call.  It owns org.ferrum.GlibService on /org/ferrum/GlibService and
 * exposes:
 *
 *   Echo(s) -> s                 activation + routing probe
 *   Emit(s) -> ()                broadcast org.ferrum.GlibService.Emitted(s)
 *   Quit() -> ()                 clean exit (connection closes; the broker
 *                                must release the name)
 *
 * Properties (org.ferrum.GlibService):
 *   Version  s  "1.0"     (read)
 *   Healthy  b  true      (read)
 *
 * The service uses the ordinary GDBus object/introspection machinery
 * (g_dbus_connection_register_object + XML), so `gdbus introspect` and
 * `gdbus call ... Properties.GetAll` exercise real GLib client/server code,
 * not a hand-rolled reply table.
 */

#include <gio/gio.h>
#include <stdio.h>
#include <string.h>

#define SERVICE_NAME "org.ferrum.GlibService"
#define SERVICE_PATH "/org/ferrum/GlibService"
#define SERVICE_IFACE "org.ferrum.GlibService"

static GMainLoop *loop;
static GDBusConnection *conn;
static int failures;
static char version[64] = "1.0";

static const char introspection_xml[] =
    "<node>"
    "  <interface name='org.ferrum.GlibService'>"
    "    <method name='Echo'>"
    "      <arg type='s' direction='in'/>"
    "      <arg type='s' direction='out'/>"
    "    </method>"
    "    <method name='Emit'>"
    "      <arg type='s' direction='in'/>"
    "    </method>"
    "    <method name='Quit'/>"
    "    <method name='Bump'>"
    "      <arg type='s' direction='in'/>"
    "    </method>"
    "    <signal name='Emitted'>"
    "      <arg type='s'/>"
    "    </signal>"
    "    <property name='Version' type='s' access='read'/>"
    "    <property name='Healthy' type='b' access='read'/>"
    "  </interface>"
    "</node>";

static void fail(const char *what, const char *detail) {
    fprintf(stderr, "GLIB-SERVICE-FAIL %s %s\n", what, detail ? detail : "");
    failures++;
}

static void on_method_call(GDBusConnection *connection, const char *sender,
                           const char *object_path, const char *interface_name,
                           const char *method_name, GVariant *parameters,
                           GDBusMethodInvocation *invocation,
                           gpointer user_data) {
    (void)connection;
    (void)object_path;
    (void)interface_name;
    (void)user_data;

    if (strcmp(method_name, "Echo") == 0) {
        const char *text = NULL;
        g_variant_get(parameters, "(&s)", &text);
        printf("GLIB-SERVICE-ECHO sender=%s text=%s\n", sender ? sender : "?",
               text ? text : "");
        fflush(stdout);
        g_dbus_method_invocation_return_value(invocation,
                                              g_variant_new("(s)", text ? text : ""));
        return;
    }
    if (strcmp(method_name, "Emit") == 0) {
        const char *text = NULL;
        g_variant_get(parameters, "(&s)", &text);
        GError *err = NULL;
        if (!g_dbus_connection_emit_signal(conn, NULL, SERVICE_PATH,
                                           SERVICE_IFACE, "Emitted",
                                           g_variant_new("(s)", text ? text : ""),
                                           &err)) {
            fail("emit", err ? err->message : "?");
            if (err)
                g_error_free(err);
        } else {
            printf("GLIB-SERVICE-EMIT text=%s\n", text ? text : "");
            fflush(stdout);
        }
        g_dbus_method_invocation_return_value(invocation, NULL);
        return;
    }
    if (strcmp(method_name, "Bump") == 0) {
        // Change the Version property and emit a real PropertiesChanged with
        // an arg0-filterable interface name.
        const char *v = NULL;
        g_variant_get(parameters, "(&s)", &v);
        snprintf(version, sizeof(version), "%s", v ? v : "1.0");
        GError *perr = NULL;
        GVariantBuilder changed;
        g_variant_builder_init(&changed, G_VARIANT_TYPE("a{sv}"));
        g_variant_builder_add(&changed, "{sv}", "Version",
                              g_variant_new_string(version));
        GVariant *pc = g_variant_new("(sa{sv}as)", SERVICE_IFACE,
                                     &changed, NULL);
        if (!g_dbus_connection_emit_signal(conn, NULL, SERVICE_PATH,
                                           "org.freedesktop.DBus.Properties",
                                           "PropertiesChanged", pc, &perr)) {
            fail("properties-changed", perr ? perr->message : "?");
            if (perr)
                g_error_free(perr);
        } else {
            printf("GLIB-SERVICE-PROPCHANGED version=%s\n", version);
            fflush(stdout);
        }
        g_dbus_method_invocation_return_value(invocation, NULL);
        return;
    }
    if (strcmp(method_name, "Quit") == 0) {
        printf("GLIB-SERVICE-QUIT\n");
        fflush(stdout);
        g_dbus_method_invocation_return_value(invocation, NULL);
        g_main_loop_quit(loop);
        return;
    }
    fail("unknown-method", method_name);
    g_dbus_method_invocation_return_dbus_error(
        invocation, "org.freedesktop.DBus.Error.UnknownMethod",
        "unknown method");
}

static GVariant *on_get_property(GDBusConnection *connection, const char *sender,
                                 const char *object_path,
                                 const char *interface_name,
                                 const char *property_name, GError **error,
                                 gpointer user_data) {
    (void)connection;
    (void)sender;
    (void)object_path;
    (void)interface_name;
    (void)user_data;
    if (strcmp(property_name, "Version") == 0)
        return g_variant_new_string(version);
    if (strcmp(property_name, "Healthy") == 0)
        return g_variant_new_boolean(TRUE);
    g_set_error(error, G_IO_ERROR, G_IO_ERROR_FAILED, "unknown property %s",
                property_name);
    return NULL;
}

static const GDBusInterfaceVTable vtable = {
    on_method_call,
    on_get_property,
    NULL,
    {0},
};

static void on_bus_acquired(GDBusConnection *connection, const char *name,
                            gpointer user_data) {
    (void)name;
    (void)user_data;
    conn = connection;
    GError *err = NULL;
    GDBusNodeInfo *info = g_dbus_node_info_new_for_xml(introspection_xml, &err);
    if (!info) {
        fail("introspection", err ? err->message : "?");
        if (err)
            g_error_free(err);
        g_main_loop_quit(loop);
        return;
    }
    guint reg = g_dbus_connection_register_object(
        connection, SERVICE_PATH, info->interfaces[0], &vtable, NULL, NULL, &err);
    if (reg == 0) {
        fail("register", err ? err->message : "?");
        if (err)
            g_error_free(err);
        g_main_loop_quit(loop);
        return;
    }
    printf("GLIB-SERVICE-READY name=%s path=%s\n", SERVICE_NAME, SERVICE_PATH);
    fflush(stdout);
}

static void on_name_acquired(GDBusConnection *connection, const char *name,
                             gpointer user_data) {
    (void)connection;
    (void)user_data;
    printf("GLIB-SERVICE-NAME name=%s\n", name);
    fflush(stdout);
}

static void on_name_lost(GDBusConnection *connection, const char *name,
                         gpointer user_data) {
    (void)connection;
    (void)user_data;
    printf("GLIB-SERVICE-NAME-LOST name=%s\n", name ? name : "?");
    fflush(stdout);
    if (loop)
        g_main_loop_quit(loop);
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    (void)argc;
    (void)argv;

    loop = g_main_loop_new(NULL, FALSE);
    guint owner = g_bus_own_name(G_BUS_TYPE_SYSTEM, SERVICE_NAME,
                                 G_BUS_NAME_OWNER_FLAGS_NONE, on_bus_acquired,
                                 on_name_acquired, on_name_lost, NULL, NULL);
    if (owner == 0) {
        fail("own-name", "g_bus_own_name returned 0");
        return 1;
    }
    g_main_loop_run(loop);
    g_bus_unown_name(owner);
    if (conn)
        g_dbus_connection_flush_sync(conn, NULL, NULL);
    g_main_loop_unref(loop);
    printf("GLIB-SERVICE-EXIT code=%d\n", failures == 0 ? 0 : 1);
    return failures == 0 ? 0 : 1;
}
