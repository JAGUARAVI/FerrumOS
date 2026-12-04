/*
 * gdbus_probe: a real GLib/GDBus client used by
 * tests/dbus/dbus_services_test.py.
 *
 * It runs in the guest through the FerrumOS Linux ABI with the host's real
 * libgio-2.0/libglib-2.0/libgobject-2.0 (staged only in the disposable test
 * image).  GDBus performs its own EXTERNAL auth (including the empty-DATA
 * cross-namespace form), Hello, utf8 validation and UNIX_FD negotiation; the
 * guest broker is the peer.  Every claim is printed as a stable line.
 *
 * Usage: gdbus-probe main SYSTEM_ADDRESS SESSION_ADDRESS [SESSION_ID]
 *
 * The optional SESSION_ID is created by the test through native loginctl and
 * is locked/unlocked through the Manager interface here.
 */
#include <gio/gio.h>
#include <glib.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/syscall.h>

#define TEST_NAME "org.ferrum.TestActivatable"
#define TEST_PATH "/org/ferrum/Test"
#define TEST_IFACE "org.ferrum.Test"
#define NET_NAME "org.ferrum.Network1"
#define NET_PATH "/org/ferrum/Network1"
#define NET_IFACE "org.ferrum.Network1"
#define SETTINGS_NAME "org.ferrum.Settings1"
#define SETTINGS_PATH "/org/ferrum/Settings1"
#define SETTINGS_IFACE "org.ferrum.Settings1"
#define LOGIN1_NAME "org.freedesktop.login1"
#define LOGIN1_PATH "/org/freedesktop/login1"
#define LOGIN1_IFACE "org.freedesktop.login1.Manager"

static int failures;

static void failf(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    printf("GDBUS-FAIL ");
    vprintf(fmt, ap);
    printf("\n");
    va_end(ap);
    failures++;
}

static const char *remote_name(GError *err) {
    if (!err)
        return "(none)";
    if (g_dbus_error_is_remote_error(err)) {
        char *name = g_dbus_error_get_remote_error(err);
        if (name) {
            static char buf[256];
            snprintf(buf, sizeof(buf), "%s", name);
            g_free(name);
            return buf;
        }
    }
    return "(local)";
}

static GDBusConnection *open_bus(const char *address, const char *tag) {
    char full[256];
    if (!address || !address[0]) {
        const char *env = g_getenv("GDBUS_WATCH_ADDRESS");
        address = (env && env[0]) ? env : g_getenv("DBUS_SESSION_BUS_ADDRESS");
        if (!address || !address[0]) {
            failf("open %s: no bus address", tag);
            return NULL;
        }
    }
    const char *use = address;
    // The native broker takes a filesystem socket path; GDBus takes a D-Bus
    // address.  Accept both spellings so the test can pass the broker CLI
    // path it also used for dbusd.
    if (!strchr(address, ':')) {
        snprintf(full, sizeof(full), "unix:path=%s", address);
        use = full;
    }
    GError *err = NULL;
    GDBusConnection *c = g_dbus_connection_new_for_address_sync(
        use,
        G_DBUS_CONNECTION_FLAGS_AUTHENTICATION_CLIENT |
            G_DBUS_CONNECTION_FLAGS_MESSAGE_BUS_CONNECTION,
        NULL, NULL, &err);
    if (!c) {
        failf("open %s name=%s message=%s", tag, remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return NULL;
    }
    printf("GDBUS-HELLO bus=%s unique=%s\n", tag,
           g_dbus_connection_get_unique_name(c));
    fflush(stdout);
    return c;
}

static GVariant *call(GDBusConnection *c, const char *dest, const char *path,
                      const char *iface, const char *member, GVariant *params,
                      const GVariantType *reply_type, GError **err) {
    return g_dbus_connection_call_sync(c, dest, path, iface, member, params,
                                       reply_type, G_DBUS_CALL_FLAGS_NONE,
                                       120000, NULL, err);
}

static gboolean name_has_owner(GDBusConnection *c, const char *name,
                               gboolean *out) {
    GError *err = NULL;
    GVariant *r = call(c, "org.freedesktop.DBus", "/org/freedesktop/DBus",
                       "org.freedesktop.DBus", "NameHasOwner",
                       g_variant_new("(s)", name), G_VARIANT_TYPE("(b)"), &err);
    if (!r) {
        failf("NameHasOwner(%s) name=%s message=%s", name, remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return FALSE;
    }
    g_variant_get(r, "(b)", out);
    g_variant_unref(r);
    return TRUE;
}

static void expect_remote_error(GDBusConnection *c, const char *label,
                                const char *dest, const char *path,
                                const char *iface, const char *member,
                                GVariant *params, const char *expected) {
    GError *err = NULL;
    GVariant *r = call(c, dest, path, iface, member, params, NULL, &err);
    if (r) {
        g_variant_unref(r);
        failf("%s unexpectedly succeeded", label);
        return;
    }
    const char *name = remote_name(err);
    printf("GDBUS-POLICY-ERROR label=%s name=%s expected=%s\n", label, name,
           expected);
    if (strcmp(name, expected) != 0)
        failf("%s returned %s, expected %s", label, name, expected);
    if (err)
        g_error_free(err);
}

static void print_owner(GDBusConnection *c, const char *name,
                        const char *label) {
    GError *err = NULL;
    GVariant *r = call(c, "org.freedesktop.DBus", "/org/freedesktop/DBus",
                       "org.freedesktop.DBus", "GetNameOwner",
                       g_variant_new("(s)", name), G_VARIANT_TYPE("(s)"), &err);
    if (!r) {
        failf("GetNameOwner(%s) name=%s message=%s", name, remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    const char *unique = NULL;
    g_variant_get(r, "(&s)", &unique);
    printf("GDBUS-OWNER label=%s unique=%s\n", label, unique ? unique : "?");
    g_variant_unref(r);
}

static void request_name_ok(GDBusConnection *c, const char *name) {
    GError *err = NULL;
    GVariant *r = call(c, "org.freedesktop.DBus", "/org/freedesktop/DBus",
                       "org.freedesktop.DBus", "RequestName",
                       g_variant_new("(su)", name, 0), G_VARIANT_TYPE("(u)"),
                       &err);
    if (!r) {
        failf("RequestName(%s) name=%s message=%s", name, remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    guint32 result = 0;
    g_variant_get(r, "(u)", &result);
    g_variant_unref(r);
    printf("GDBUS-NAME owned=%s result=%u\n", name, result);
    if (result != 1 && result != 4)
        failf("RequestName(%s) result=%u", name, result);
}

static void check_autostart(GDBusConnection *c) {
    gboolean has = TRUE;
    if (name_has_owner(c, TEST_NAME, &has))
        printf("GDBUS-ACTIVATABLE before=%d\n", has ? 1 : 0);
    if (has)
        failf("test service was already running before the activation call");

    GError *err = NULL;
    GVariant *r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "Echo",
                       g_variant_new("(s)", "activated"),
                       G_VARIANT_TYPE("(s)"), &err);
    if (!r) {
        failf("Echo activation name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    const char *echo = NULL;
    g_variant_get(r, "(&s)", &echo);
    printf("GDBUS-ACTIVATION echo=%s\n", echo ? echo : "?");
    gboolean ok = echo && strcmp(echo, "activated") == 0;
    if (!ok)
        failf("activation Echo reply mismatch");
    g_variant_unref(r);

    has = FALSE;
    if (name_has_owner(c, TEST_NAME, &has))
        printf("GDBUS-ACTIVATABLE after=%d\n", has ? 1 : 0);
    if (!has)
        failf("activated service does not own %s", TEST_NAME);
    print_owner(c, TEST_NAME, "test-init");

    guint32 pid1 = 0;
    r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "Pid", NULL,
             G_VARIANT_TYPE("(u)"), &err);
    if (!r) {
        failf("Pid name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    g_variant_get(r, "(u)", &pid1);
    g_variant_unref(r);
    printf("GDBUS-ACTIVATION pid=%u\n", pid1);

    // A real error reply from the activated service.
    expect_remote_error(c, "service-fail", TEST_NAME, TEST_PATH, TEST_IFACE,
                        "Fail", NULL, "org.ferrum.Test.Error.Boom");

    // UNIX_FD both directions: the client sends a memfd, the service reads
    // and uppercases it, writes a new memfd, and returns its handle.
    int fd = (int)syscall(SYS_memfd_create, "gdbus-probe", 0);
    if (fd < 0) {
        failf("memfd_create failed");
    } else {
        const char *payload = "ferrum-dbus-fd";
        if (write(fd, payload, strlen(payload)) != (ssize_t)strlen(payload))
            failf("memfd write failed");
        lseek(fd, 0, SEEK_SET);
        GUnixFDList *out_list = g_unix_fd_list_new();
        GError *ferr = NULL;
        gint idx = g_unix_fd_list_append(out_list, fd, &ferr);
        if (idx < 0) {
            failf("g_unix_fd_list_append name=%s message=%s", remote_name(ferr),
                  ferr ? ferr->message : "?");
        } else {
            GUnixFDList *in_list = NULL;
            GError *cerr = NULL;
            r = g_dbus_connection_call_with_unix_fd_list_sync(
                c, TEST_NAME, TEST_PATH, TEST_IFACE, "FdEcho",
                g_variant_new("(h)", idx), G_VARIANT_TYPE("(h)"),
                G_DBUS_CALL_FLAGS_NONE, 120000, out_list, &in_list, NULL,
                &cerr);
            if (!r) {
                failf("FdEcho name=%s message=%s", remote_name(cerr),
                      cerr ? cerr->message : "?");
                if (cerr)
                    g_error_free(cerr);
            } else {
                gint32 ridx = -1;
                g_variant_get(r, "(h)", &ridx);
                GError *gerr = NULL;
                int rfd = in_list ? g_unix_fd_list_get(in_list, ridx, &gerr) : -1;
                if (rfd < 0) {
                    failf("g_unix_fd_list_get name=%s message=%s",
                          remote_name(gerr), gerr ? gerr->message : "?");
                } else {
                    char buf[128];
                    lseek(rfd, 0, SEEK_SET);
                    ssize_t n = read(rfd, buf, sizeof(buf) - 1);
                    if (n < 0)
                        n = 0;
                    buf[n] = 0;
                    printf("GDBUS-FD-ECHO data=%s\n", buf);
                    if (strcmp(buf, "FERRUM-DBUS-FD") != 0)
                        failf("fd echo payload mismatch: %s", buf);
                    close(rfd);
                }
                if (in_list)
                    g_object_unref(in_list);
                g_variant_unref(r);
            }
            g_object_unref(out_list);
        }
        close(fd);
    }

    // Exit and re-activate: the broker must release the name and spawn a
    // fresh process on the next call.
    r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "Exit", NULL, NULL, &err);
    if (!r) {
        failf("Exit name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    g_variant_unref(r);
    g_usleep(1500000);
    has = TRUE;
    if (name_has_owner(c, TEST_NAME, &has))
        printf("GDBUS-ACTIVATABLE after-exit=%d\n", has ? 1 : 0);
    if (has)
        failf("name %s survived service exit", TEST_NAME);
    guint32 pid2 = 0;
    r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "Pid", NULL,
             G_VARIANT_TYPE("(u)"), &err);
    if (!r) {
        failf("restart Pid name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    g_variant_get(r, "(u)", &pid2);
    g_variant_unref(r);
    printf("GDBUS-ACTIVATION-RESTART pid1=%u pid2=%u\n", pid1, pid2);
    // The OS may reuse the same pid immediately; the new bus connection
    // identity is the restart evidence and the test compares name owners.
    if (pid1 == 0 || pid2 == 0)
        failf("activation restart did not report a service pid");
    print_owner(c, TEST_NAME, "test");
}

static void check_policy(GDBusConnection *c) {
    // Own policy: a user-specific deny and a group-specific deny.  The test
    // policy has a wildcard allow first, so these also prove last-match-wins.
    expect_remote_error(c, "own-user", "org.freedesktop.DBus",
                        "/org/freedesktop/DBus", "org.freedesktop.DBus",
                        "RequestName",
                        g_variant_new("(su)", "org.ferrum.PolicyDenied", 0),
                        "org.freedesktop.DBus.Error.AccessDenied");
    expect_remote_error(c, "own-group", "org.freedesktop.DBus",
                        "/org/freedesktop/DBus", "org.freedesktop.DBus",
                        "RequestName",
                        g_variant_new("(su)", "org.ferrum.GroupDenied", 0),
                        "org.freedesktop.DBus.Error.AccessDenied");
    // Send policy: denied before service resolution, so this proves the
    // policy check rather than ServiceUnknown.
    expect_remote_error(c, "send-destination", "org.ferrum.DeniedTarget",
                        "/org/ferrum/Denied", "org.ferrum.Denied", "Call",
                        NULL, "org.freedesktop.DBus.Error.AccessDenied");
}

static void check_receive_policy(GDBusConnection *c, GDBusConnection *session) {
    request_name_ok(c, "org.ferrum.PolicySender");
    print_owner(c, "org.ferrum.PolicySender", "policy");
    GError *err = NULL;
    if (!g_dbus_connection_emit_signal(
            c, NULL, "/org/ferrum/Policy", "org.ferrum.Policy",
            "DeniedSignal", g_variant_new("(s)", "blocked"), &err)) {
        failf("emit denied signal name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
    }
    g_dbus_connection_flush_sync(c, NULL, NULL);
    printf("GDBUS-SIGNAL-EMITTED sender=org.ferrum.PolicySender member=DeniedSignal\n");

    // The allowed signal comes from the activated test service whose
    // well-known name is not matched by the receive deny rule.
    gboolean has = FALSE;
    if (name_has_owner(c, TEST_NAME, &has) && !has) {
        GVariant *r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "Echo",
                           g_variant_new("(s)", "warm"), G_VARIANT_TYPE("(s)"),
                           &err);
        if (r)
            g_variant_unref(r);
        else if (err)
            g_error_free(err);
    }
    GVariant *r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "EmitSignal",
                       g_variant_new("(s)", "allowed"), NULL, &err);
    if (!r) {
        failf("EmitSignal name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
    } else {
        g_variant_unref(r);
        printf("GDBUS-SIGNAL-CALLED sender=%s member=TestSignal\n", TEST_NAME);
    }
    (void)session;
}

/* A watched signal captured by a monitor connection. */
struct signal_watch {
    gboolean seen;
    gboolean saw_fd;
    char body[256];
    char marker[64];
};

static struct signal_watch g_watch;

static void on_watched_signal(GDBusConnection *conn, const char *sender,
                              const char *object_path, const char *iface,
                              const char *signal, GVariant *params,
                              gpointer user_data) {
    (void)conn;
    (void)sender;
    (void)object_path;
    (void)iface;
    (void)signal;
    (void)user_data;
    g_watch.seen = TRUE;
    if (params) {
        GVariant *first = g_variant_get_child_value(params, 0);
        const char *text = NULL;
        if (g_variant_is_of_type(first, G_VARIANT_TYPE_STRING)) {
            text = g_variant_get_string(first, NULL);
            snprintf(g_watch.body, sizeof(g_watch.body), "%s", text ? text : "");
        }
        g_variant_unref(first);
        if (g_variant_n_children(params) >= 2) {
            GVariant *second = g_variant_get_child_value(params, 1);
            if (g_variant_is_of_type(second, G_VARIANT_TYPE_HANDLE))
                g_watch.saw_fd = TRUE;
            g_variant_unref(second);
        }
    }
}

static void check_fd_reply_and_signal(GDBusConnection *c) {
    GError *err = NULL;
    // SCM_RIGHTS in a method reply: FdReply returns a fresh memfd.
    GVariant *r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "FdReply",
                       g_variant_new("(s)", "reply-fd-payload"),
                       G_VARIANT_TYPE("(h)"), &err);
    if (!r) {
        failf("FdReply name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    gint32 h = -1;
    g_variant_get(r, "(h)", &h);
    g_variant_unref(r);
    // A method reply carrying a descriptor must arrive with a GUnixFDList.
    // GDBus exposes it through the same call_with_unix_fd_list path, so use
    // that instead of the plain call above.
    if (h >= 0) {
        printf("GDBUS-FD-REPLY idx=%d (no list)\n", h);
        failf("plain call returned a handle without a GUnixFDList");
    }

    // Use the fd-list API for a real reply.
    GUnixFDList *out_list = g_unix_fd_list_new();
    GUnixFDList *in_list = NULL;
    r = g_dbus_connection_call_with_unix_fd_list_sync(
        c, TEST_NAME, TEST_PATH, TEST_IFACE, "FdReply",
        g_variant_new("(s)", "reply-fd-payload"), G_VARIANT_TYPE("(h)"),
        G_DBUS_CALL_FLAGS_NONE, 120000, out_list, &in_list, NULL, &err);
    if (!r) {
        failf("FdReply fd-list name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        g_object_unref(out_list);
        return;
    }
    gint32 idx = -1;
    g_variant_get(r, "(h)", &idx);
    g_variant_unref(r);
    int fd = in_list ? g_unix_fd_list_get(in_list, idx, &err) : -1;
    if (fd < 0) {
        failf("FdReply inline fd missing name=%s message=%s",
              remote_name(err), err ? err->message : "?");
        if (in_list)
            g_object_unref(in_list);
        g_object_unref(out_list);
        return;
    }
    char buf[128];
    lseek(fd, 0, SEEK_SET);
    ssize_t n = read(fd, buf, sizeof(buf) - 1);
    if (n < 0)
        n = 0;
    buf[n] = 0;
    printf("GDBUS-FD-REPLY-CONTENT data=%s\n", buf);
    if (strcmp(buf, "reply-fd-payload") != 0)
        failf("fd reply payload mismatch: %s", buf);
    close(fd);
    if (in_list)
        g_object_unref(in_list);
    g_object_unref(out_list);

    // SCM_RIGHTS in a broadcast signal, received by a real match rule on a
    // second connection.
    GDBusConnection *watch = open_bus(NULL, "watch");
    if (!watch) {
        failf("could not open the signal-watch connection");
        return;
    }
    guint sub = g_dbus_connection_signal_subscribe(
        watch, TEST_NAME, TEST_IFACE, "FdTestSignal", TEST_PATH, NULL,
        G_DBUS_SIGNAL_FLAGS_NONE, on_watched_signal, NULL, NULL);
    g_dbus_connection_flush_sync(watch, NULL, NULL);
    printf("GDBUS-FD-SIGNAL-SUBSCRIBED\n");
    r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "FdSignal",
             g_variant_new("(s)", "signal-fd-payload"), NULL, &err);
    if (!r) {
        failf("FdSignal name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
    } else {
        g_variant_unref(r);
    }
    for (int i = 0; i < 100 && !g_watch.seen; i++)
        g_usleep(50000);
    g_dbus_connection_signal_unsubscribe(watch, sub);
    g_object_unref(watch);
    if (!g_watch.seen)
        failf("FdTestSignal was not delivered to the match rule");
    printf("GDBUS-FD-SIGNAL body=%s saw_fd=%u\n", g_watch.body,
           g_watch.saw_fd ? 1 : 0);
    if (!g_watch.saw_fd)
        failf("FdTestSignal arrived without its descriptor");
}

static void check_match_filters(GDBusConnection *c) {
    // arg0 and arg1 rules must both gate the same signal.  The service emits
    // Pinged(string, string); only the matching pair is delivered.
    request_name_ok(c, "org.ferrum.FilterTarget");
    GDBusConnection *watch = open_bus(NULL, "filter");
    if (!watch) {
        failf("could not open the filter-watch connection");
        return;
    }
    GError *lerr = NULL;
    GDBusConnection *bus = g_bus_get_sync(G_BUS_TYPE_SESSION, NULL, &lerr);
    (void)bus;
    if (lerr)
        g_error_free(lerr);
    // AddMatch with arg0 + arg1 directly on the raw connection.
    const char *rule =
        "type='signal',interface='" TEST_IFACE "',member='Pinged',"
        "arg0='alpha',arg1='beta'";
    GVariant *mr = g_dbus_connection_call_sync(
        watch, "org.freedesktop.DBus", "/org/freedesktop/DBus",
        "org.freedesktop.DBus", "AddMatch", g_variant_new("(s)", rule),
        NULL, G_DBUS_CALL_FLAGS_NONE, 30000, NULL, &lerr);
    if (!mr) {
        failf("AddMatch(arg0,arg1) name=%s message=%s", remote_name(lerr),
              lerr ? lerr->message : "?");
        if (lerr)
            g_error_free(lerr);
        g_object_unref(watch);
        return;
    }
    g_variant_unref(mr);
    g_watch.seen = FALSE;
    guint sub = g_dbus_connection_signal_subscribe(
        watch, TEST_NAME, TEST_IFACE, "Pinged", TEST_PATH, NULL,
        G_DBUS_SIGNAL_FLAGS_NONE, on_watched_signal, NULL, NULL);
    // Non-matching args: must not arrive.
    GError *err = NULL;
    GVariant *r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "EmitArgs",
                       g_variant_new("(ss)", "alpha", "gamma"), NULL, &err);
    if (r)
        g_variant_unref(r);
    else if (err)
        g_error_free(err);
    for (int i = 0; i < 40 && !g_watch.seen; i++)
        g_usleep(50000);
    if (g_watch.seen)
        failf("arg1 mismatch was delivered");
    r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "EmitArgs",
             g_variant_new("(ss)", "alpha", "beta"), NULL, &err);
    if (!r) {
        failf("EmitArgs name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
    } else {
        g_variant_unref(r);
    }
    for (int i = 0; i < 100 && !g_watch.seen; i++)
        g_usleep(50000);
    g_dbus_connection_signal_unsubscribe(watch, sub);
    g_object_unref(watch);
    if (!g_watch.seen)
        failf("arg0+arg1 matching signal was not delivered");
    printf("GDBUS-MATCH-ARGS body=%s\n", g_watch.body);
}

static void check_monitor(GDBusConnection *c) {
    // BecomeMonitor on a dedicated connection; a normal call on the test
    // connection must be visible to it.
    GDBusConnection *mon = open_bus(NULL, "monitor");
    if (!mon) {
        failf("could not open the monitor connection");
        return;
    }
    g_watch.seen = FALSE;
    guint sub = g_dbus_connection_signal_subscribe(
        mon, NULL, NULL, NULL, NULL, NULL, G_DBUS_SIGNAL_FLAGS_NONE,
        on_watched_signal, NULL, NULL);
    GError *err = NULL;
    GVariant *r = g_dbus_connection_call_sync(
        mon, "org.freedesktop.DBus", "/org/freedesktop/DBus",
        "org.freedesktop.DBus.Monitoring", "BecomeMonitor",
        g_variant_new("(asu)", NULL, 0), NULL, G_DBUS_CALL_FLAGS_NONE,
        30000, NULL, &err);
    if (!r) {
        failf("BecomeMonitor name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        g_dbus_connection_signal_unsubscribe(mon, sub);
        g_object_unref(mon);
        return;
    }
    g_variant_unref(r);
    printf("GDBUS-MONITOR-READY\n");
    // The monitor must see the next method call on the bus.
    r = call(c, TEST_NAME, TEST_PATH, TEST_IFACE, "Echo",
             g_variant_new("(s)", "monitor-visible"), G_VARIANT_TYPE("(s)"),
             &err);
    if (!r) {
        failf("monitor probe Echo name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
    } else {
        g_variant_unref(r);
    }
    for (int i = 0; i < 100 && !g_watch.seen; i++)
        g_usleep(50000);
    g_dbus_connection_signal_unsubscribe(mon, sub);
    g_object_unref(mon);
    if (!g_watch.seen)
        failf("BecomeMonitor did not receive the routed method call");
    printf("GDBUS-MONITOR-SEEN\n");
}

static void check_network(GDBusConnection *c) {
    GError *err = NULL;
    GVariant *r = call(c, NET_NAME, NET_PATH,
                       "org.freedesktop.DBus.Properties", "GetAll",
                       g_variant_new("(s)", NET_IFACE),
                       G_VARIANT_TYPE("(a{sv})"), &err);
    if (!r) {
        failf("Network1.GetAll name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    GVariant *dict = NULL;
    g_variant_get(r, "(@a{sv})", &dict);
    const char *addr = NULL;
    const char *host = NULL;
    gboolean present = FALSE;
    guint32 prefix = 0;
    g_variant_lookup(dict, "Address", "&s", &addr);
    g_variant_lookup(dict, "Hostname", "&s", &host);
    g_variant_lookup(dict, "Present", "b", &present);
    g_variant_lookup(dict, "Prefix", "u", &prefix);
    printf("GDBUS-NETWORK present=%u address=%s prefix=%u hostname=%s\n",
           present ? 1 : 0, addr ? addr : "", prefix, host ? host : "");
    if (!addr || addr[0] == 0 || !host || host[0] == 0 || !present)
        failf("network properties were empty or present was false");
    g_variant_unref(dict);
    g_variant_unref(r);
}

static void check_settings(GDBusConnection *c) {
    GError *err = NULL;
    GVariant *r = call(c, SETTINGS_NAME, SETTINGS_PATH, SETTINGS_IFACE, "Get",
                       g_variant_new("(s)", "theme"), G_VARIANT_TYPE("(s)"),
                       &err);
    if (!r) {
        failf("Settings.Get name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    const char *before = NULL;
    g_variant_get(r, "(&s)", &before);
    printf("GDBUS-SETTINGS theme-before=%s\n", before ? before : "?");
    g_variant_unref(r);

    r = call(c, SETTINGS_NAME, SETTINGS_PATH, SETTINGS_IFACE, "Set",
             g_variant_new("(ss)", "theme", "nocturne"), NULL, &err);
    if (!r) {
        failf("Settings.Set name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    g_variant_unref(r);

    r = call(c, SETTINGS_NAME, SETTINGS_PATH, SETTINGS_IFACE, "Get",
             g_variant_new("(s)", "theme"), G_VARIANT_TYPE("(s)"), &err);
    if (!r) {
        failf("Settings.Get after Set name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    const char *after = NULL;
    g_variant_get(r, "(&s)", &after);
    printf("GDBUS-SETTINGS theme-after=%s\n", after ? after : "?");
    if (!after || strcmp(after, "nocturne") != 0)
        failf("settings write did not persist");
    g_variant_unref(r);

    // Invalid value must be refused by the service and leave the store intact.
    expect_remote_error(c, "settings-invalid", SETTINGS_NAME, SETTINGS_PATH,
                        SETTINGS_IFACE, "Set",
                        g_variant_new("(ss)", "net.prefix", "99"),
                        "org.freedesktop.DBus.Error.InvalidArgs");
}

static void check_login1(GDBusConnection *c, const char *session_id) {
    GError *err = NULL;
    GVariant *r = call(c, LOGIN1_NAME, LOGIN1_PATH, LOGIN1_IFACE,
                       "ListSessions", NULL, G_VARIANT_TYPE("(a(susso))"),
                       &err);
    if (!r) {
        failf("ListSessions name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
        return;
    }
    GVariant *arr = NULL;
    g_variant_get(r, "(@a(susso))", &arr);
    gsize n = g_variant_n_children(arr);
    printf("GDBUS-LOGIN1 sessions=%zu\n", n);
    if (session_id && session_id[0]) {
        // A live session created through native loginctl must be visible here.
        if (n < 1)
            failf("GDBus ListSessions did not see the live session");
        gboolean matched = FALSE;
        for (gsize i = 0; i < n; i++) {
            GVariant *item = g_variant_get_child_value(arr, i);
            const char *id = NULL;
            const char *user = NULL;
            const char *seat = NULL;
            const char *spath = NULL;
            guint32 uid = 0;
            g_variant_get(item, "(&su&s&s&o)", &id, &uid, &user, &seat,
                          &spath);
            if (id && strcmp(id, session_id) == 0)
                matched = TRUE;
            g_variant_unref(item);
        }
        if (!matched)
            failf("GDBus ListSessions did not include session %s", session_id);
        GVariant *lr = call(c, LOGIN1_NAME, LOGIN1_PATH, LOGIN1_IFACE,
                            "LockSession", g_variant_new("(s)", session_id),
                            NULL, &err);
        if (!lr) {
            failf("LockSession name=%s message=%s", remote_name(err),
                  err ? err->message : "?");
            if (err)
                g_error_free(err);
        } else {
            g_variant_unref(lr);
            printf("GDBUS-LOGIN1 lock=%s ok\n", session_id);
        }
        lr = call(c, LOGIN1_NAME, LOGIN1_PATH, LOGIN1_IFACE, "UnlockSession",
                  g_variant_new("(s)", session_id), NULL, &err);
        if (!lr) {
            failf("UnlockSession name=%s message=%s", remote_name(err),
                  err ? err->message : "?");
            if (err)
                g_error_free(err);
        } else {
            g_variant_unref(lr);
            printf("GDBUS-LOGIN1 unlock=%s ok\n", session_id);
        }
    }
    g_variant_unref(arr);
    g_variant_unref(r);
}

static void check_can_power(GDBusConnection *c) {
    const char *ops[2] = {"CanPowerOff", "CanReboot"};
    for (int i = 0; i < 2; i++) {
        GError *err = NULL;
        GVariant *r = call(c, LOGIN1_NAME, LOGIN1_PATH, LOGIN1_IFACE, ops[i],
                           NULL, G_VARIANT_TYPE("(s)"), &err);
        if (!r) {
            failf("%s name=%s message=%s", ops[i], remote_name(err),
                  err ? err->message : "?");
            if (err)
                g_error_free(err);
            continue;
        }
        const char *s = NULL;
        g_variant_get(r, "(&s)", &s);
        printf("GDBUS-LOGIN1 %s=%s\n", ops[i], s ? s : "?");
        g_variant_unref(r);
    }
}

static GVariant *get_all(GDBusConnection *c, const char *dest,
                         const char *path, const char *iface, GError **err) {
    GVariant *r = call(c, dest, path, "org.freedesktop.DBus.Properties",
                       "GetAll", g_variant_new("(s)", iface),
                       G_VARIANT_TYPE("(a{sv})"), err);
    if (!r)
        return NULL;
    GVariant *dict = NULL;
    g_variant_get(r, "(@a{sv})", &dict);
    g_variant_unref(r);
    return dict;
}

static void check_networkmanager(GDBusConnection *c) {
    const char *name = "org.freedesktop.NetworkManager";
    const char *root = "/org/freedesktop/NetworkManager";
    const char *iface = "org.freedesktop.NetworkManager";
    const char *dev = "/org/freedesktop/NetworkManager/Devices/1";
    const char *dev_iface = "org.freedesktop.NetworkManager.Device";
    const char *conn = "/org/freedesktop/NetworkManager/Settings/1";
    const char *conn_iface = "org.freedesktop.NetworkManager.Settings.Connection";
    const char *ip4 = "/org/freedesktop/NetworkManager/IP4Config/1";
    const char *ip4_iface = "org.freedesktop.NetworkManager.IP4Config";

    gboolean has = TRUE;
    if (name_has_owner(c, name, &has))
        printf("GDBUS-NM-ACTIVATABLE before=%d\n", has ? 1 : 0);
    GError *err = NULL;
    GVariant *r = call(c, name, root, iface, "GetDevices", NULL,
                       G_VARIANT_TYPE("(ao)"), &err);
    if (!r) {
        failf("NetworkManager.GetDevices name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    GVariant *devs = NULL;
    g_variant_get(r, "(@ao)", &devs);
    gsize ndev = g_variant_n_children(devs);
    printf("GDBUS-NM-DEVICES count=%zu\n", ndev);
    if (ndev != 1)
        failf("NetworkManager exposed %zu devices, expected 1", ndev);
    const char *dev_path = NULL;
    GVariant *d0 = g_variant_get_child_value(devs, 0);
    dev_path = g_variant_get_string(d0, NULL);
    printf("GDBUS-NM-DEVICE path=%s\n", dev_path ? dev_path : "?");
    g_variant_unref(d0);
    g_variant_unref(devs);
    g_variant_unref(r);

    GVariant *dict = get_all(c, name, root, iface, &err);
    if (!dict) {
        failf("NetworkManager Manager.GetAll name=%s message=%s",
              remote_name(err), err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    guint32 state = 0, connectivity = 0;
    gboolean networking = FALSE;
    const char *version = "", *primary = "";
    g_variant_lookup(dict, "State", "u", &state);
    g_variant_lookup(dict, "Connectivity", "u", &connectivity);
    g_variant_lookup(dict, "NetworkingEnabled", "b", &networking);
    g_variant_lookup(dict, "Version", "&s", &version);
    g_variant_lookup(dict, "PrimaryConnection", "&o", &primary);
    printf("GDBUS-NM state=%u connectivity=%u networking=%d version=%s primary=%s\n",
           state, connectivity, networking ? 1 : 0, version ? version : "",
           primary ? primary : "");
    if (connectivity != 3 || state < 50 || !networking || !version || !version[0])
        failf("NetworkManager live state is not a connected wired link");
    if (strcmp(primary, "/") == 0)
        failf("NetworkManager reported no primary connection");
    g_variant_unref(dict);

    r = call(c, name, root, iface, "GetDeviceByIpIface",
             g_variant_new("(s)", "eth0"), G_VARIANT_TYPE("(o)"), &err);
    if (!r) {
        failf("GetDeviceByIpIface name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        const char *p = NULL;
        g_variant_get(r, "(&o)", &p);
        printf("GDBUS-NM-IPIFACE eth0=%s\n", p ? p : "?");
        if (!p || strcmp(p, dev) != 0)
            failf("GetDeviceByIpIface did not return the live device");
        g_variant_unref(r);
    }
    expect_remote_error(c, "nm-unknown-iface", name, root, iface,
                        "GetDeviceByIpIface", g_variant_new("(s)", "wlan0"),
                        "org.freedesktop.NetworkManager.UnknownDevice");

    dict = get_all(c, name, dev, dev_iface, &err);
    if (!dict) {
        failf("NetworkManager Device.GetAll name=%s message=%s",
              remote_name(err), err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    const char *ifname = "", *ipiface = "", *hw = "";
    guint32 dtype = 0, dstate = 0;
    g_variant_lookup(dict, "Interface", "&s", &ifname);
    g_variant_lookup(dict, "IpInterface", "&s", &ipiface);
    g_variant_lookup(dict, "HwAddress", "&s", &hw);
    g_variant_lookup(dict, "DeviceType", "u", &dtype);
    g_variant_lookup(dict, "State", "u", &dstate);
    printf("GDBUS-NM-DEVPROP interface=%s ipiface=%s type=%u state=%u hw=%s\n",
           ifname ? ifname : "", ipiface ? ipiface : "", dtype, dstate,
           hw ? hw : "");
    if (!ifname || strcmp(ifname, "eth0") != 0 || dtype != 1 || dstate != 100 ||
        !hw || !hw[0])
        failf("NetworkManager device properties are not live");
    g_variant_unref(dict);

    r = call(c, name, "/org/freedesktop/NetworkManager/Settings",
             "org.freedesktop.NetworkManager.Settings", "ListConnections", NULL,
             G_VARIANT_TYPE("(ao)"), &err);
    if (!r) {
        failf("NetworkManager ListConnections name=%s message=%s",
              remote_name(err), err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        GVariant *conns = NULL;
        g_variant_get(r, "(@ao)", &conns);
        printf("GDBUS-NM-CONNECTIONS count=%zu\n", g_variant_n_children(conns));
        if (g_variant_n_children(conns) != 1)
            failf("NetworkManager ListConnections is not the live profile");
        g_variant_unref(conns);
        g_variant_unref(r);
    }

    r = call(c, name, conn, conn_iface, "GetSettings", NULL,
             G_VARIANT_TYPE("(a{sa{sv}})"), &err);
    if (!r) {
        failf("NetworkManager GetSettings name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        GVariant *settings = NULL;
        g_variant_get(r, "(@a{sa{sv}})", &settings);
        GVariant *connection = g_variant_lookup_value(
            settings, "connection", G_VARIANT_TYPE("a{sv}"));
        GVariant *ipv4 = g_variant_lookup_value(
            settings, "ipv4", G_VARIANT_TYPE("a{sv}"));
        const char *id = "", *uuid = "", *ctype = "", *method = "";
        if (connection) {
            g_variant_lookup(connection, "id", "&s", &id);
            g_variant_lookup(connection, "uuid", "&s", &uuid);
            g_variant_lookup(connection, "type", "&s", &ctype);
        }
        if (ipv4)
            g_variant_lookup(ipv4, "method", "&s", &method);
        printf("GDBUS-NM-CONN id=%s uuid=%s type=%s method=%s\n",
               id ? id : "", uuid ? uuid : "", ctype ? ctype : "",
               method ? method : "");
        if (!id || strcmp(id, "Ferrum Wired") != 0 || !uuid || !uuid[0] ||
            !ctype || strcmp(ctype, "802-3-ethernet") != 0 ||
            !method || (strcmp(method, "auto") != 0 && strcmp(method, "manual") != 0))
            failf("NetworkManager GetSettings is not the live profile");
        if (connection) g_variant_unref(connection);
        if (ipv4) g_variant_unref(ipv4);
        g_variant_unref(settings);
        g_variant_unref(r);
    }

    dict = get_all(c, name, ip4, ip4_iface, &err);
    if (!dict) {
        failf("NetworkManager IP4Config.GetAll name=%s message=%s",
              remote_name(err), err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        GVariant *addrs = g_variant_lookup_value(
            dict, "Addresses", G_VARIANT_TYPE("aau"));
        guint32 addr = 0, prefix = 0;
        if (addrs && g_variant_n_children(addrs) > 0) {
            GVariant *entry = g_variant_get_child_value(addrs, 0);
            if (g_variant_n_children(entry) >= 2) {
                GVariant *av = g_variant_get_child_value(entry, 0);
                GVariant *pv = g_variant_get_child_value(entry, 1);
                addr = g_variant_get_uint32(av);
                prefix = g_variant_get_uint32(pv);
                g_variant_unref(av);
                g_variant_unref(pv);
            }
            g_variant_unref(entry);
        }
        printf("GDBUS-NM-IP4 address=%u.%u.%u.%u prefix=%u\n",
               (addr >> 24) & 0xff, (addr >> 16) & 0xff, (addr >> 8) & 0xff,
               addr & 0xff, prefix);
        if (!addrs || addr == 0 || prefix == 0)
            failf("NetworkManager IP4Config has no live address");
        if (addrs) g_variant_unref(addrs);
        g_variant_unref(dict);
    }

    r = call(c, name, root, iface, "CheckConnectivity", NULL,
             G_VARIANT_TYPE("(u)"), &err);
    if (r) {
        guint32 conn = 0;
        g_variant_get(r, "(u)", &conn);
        printf("GDBUS-NM-CHECK connectivity=%u\n", conn);
        g_variant_unref(r);
    } else {
        failf("CheckConnectivity name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    }

    r = call(c, name, root, iface, "GetPermissions", NULL,
             G_VARIANT_TYPE("(a{ss})"), &err);
    if (r) {
        GVariant *perms = NULL;
        g_variant_get(r, "(@a{ss})", &perms);
        const char *v = "";
        g_variant_lookup(perms, "org.freedesktop.NetworkManager.network-control",
                         "&s", &v);
        printf("GDBUS-NM-PERMISSION network-control=%s\n", v ? v : "");
        if (!v || strcmp(v, "yes") != 0)
            failf("root network-control permission is not yes");
        g_variant_unref(perms);
        g_variant_unref(r);
    } else {
        failf("GetPermissions name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    }

    // Activation performs a real bounded DHCP renew (or re-applies the live
    // static address) and returns the same stable active-connection path.
    r = call(c, name, root, iface, "ActivateConnection",
             g_variant_new("(ooo)", conn, dev, "/"), G_VARIANT_TYPE("(o)"),
             &err);
    if (!r) {
        failf("ActivateConnection name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        const char *active = NULL;
        g_variant_get(r, "(&o)", &active);
        printf("GDBUS-NM-ACTIVATE active=%s\n", active ? active : "?");
        if (!active || strcmp(active, "/org/freedesktop/NetworkManager/ActiveConnection/1") != 0)
            failf("ActivateConnection returned a different active path");
        expect_remote_error(c, "nm-deactivate", name, root, iface,
                            "DeactivateConnection",
                            g_variant_new("(o)", active),
                            "org.freedesktop.DBus.Error.NotSupported");
        g_variant_unref(r);
    }
    printf("GDBUS-NM-DONE\n");
}

static void check_upower(GDBusConnection *c) {
    const char *name = "org.freedesktop.UPower";
    const char *root = "/org/freedesktop/UPower";
    const char *iface = "org.freedesktop.UPower";
    const char *disp = "/org/freedesktop/UPower/devices/DisplayDevice";
    const char *dev_iface = "org.freedesktop.UPower.Device";
    gboolean has = TRUE;
    if (name_has_owner(c, name, &has))
        printf("GDBUS-UPOWER-ACTIVATABLE before=%d\n", has ? 1 : 0);
    GError *err = NULL;
    GVariant *r = call(c, name, root, iface, "EnumerateDevices", NULL,
                       G_VARIANT_TYPE("(ao)"), &err);
    if (!r) {
        failf("UPower.EnumerateDevices name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    GVariant *devs = NULL;
    g_variant_get(r, "(@ao)", &devs);
    printf("GDBUS-UPOWER devices=%zu\n", g_variant_n_children(devs));
    if (g_variant_n_children(devs) != 0)
        failf("UPower invented power devices");
    g_variant_unref(devs);
    g_variant_unref(r);

    r = call(c, name, root, iface, "GetDisplayDevice", NULL,
             G_VARIANT_TYPE("(o)"), &err);
    if (!r) {
        failf("UPower.GetDisplayDevice name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    const char *dp = NULL;
    g_variant_get(r, "(&o)", &dp);
    printf("GDBUS-UPOWER-DISPLAY path=%s\n", dp ? dp : "?");
    if (!dp || strcmp(dp, disp) != 0)
        failf("UPower display device path is wrong");
    g_variant_unref(r);

    GVariant *dict = get_all(c, name, disp, dev_iface, &err);
    if (!dict) {
        failf("UPower DisplayDevice.GetAll name=%s message=%s",
              remote_name(err), err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        gboolean present = TRUE;
        guint32 type = 99, state = 99, warn = 99, level = 99;
        double pct = -1.0;
        g_variant_lookup(dict, "IsPresent", "b", &present);
        g_variant_lookup(dict, "Type", "u", &type);
        g_variant_lookup(dict, "State", "u", &state);
        g_variant_lookup(dict, "WarningLevel", "u", &warn);
        g_variant_lookup(dict, "BatteryLevel", "u", &level);
        g_variant_lookup(dict, "Percentage", "d", &pct);
        printf("GDBUS-UPOWER-DISPLAY present=%d type=%u state=%u percentage=%.1f warning=%u level=%u\n",
               present ? 1 : 0, type, state, pct, warn, level);
        if (present || pct != 0.0 || type != 0 || state != 0)
            failf("UPower DisplayDevice fabricated battery state");
        g_variant_unref(dict);
    }

    dict = get_all(c, name, root, iface, &err);
    if (!dict) {
        failf("UPower.GetAll name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        gboolean on_battery = TRUE, lid = TRUE;
        const char *ver = "";
        g_variant_lookup(dict, "OnBattery", "b", &on_battery);
        g_variant_lookup(dict, "LidIsPresent", "b", &lid);
        g_variant_lookup(dict, "DaemonVersion", "&s", &ver);
        printf("GDBUS-UPOWER-PROPS version=%s on_battery=%d lid=%d\n",
               ver ? ver : "", on_battery ? 1 : 0, lid ? 1 : 0);
        if (on_battery || lid || !ver || !ver[0])
            failf("UPower manager properties are not the honest desktop state");
        g_variant_unref(dict);
    }

    r = call(c, name, root, iface, "GetCriticalAction", NULL,
             G_VARIANT_TYPE("(s)"), &err);
    if (r) {
        const char *a = NULL;
        g_variant_get(r, "(&s)", &a);
        printf("GDBUS-UPOWER-CRITICAL action=%s\n", a ? a : "?");
        g_variant_unref(r);
    } else {
        failf("UPower.GetCriticalAction name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    }

    expect_remote_error(c, "upower-refresh", name, disp, dev_iface, "Refresh",
                        NULL, "org.freedesktop.UPower.Device.GeneralError");
    printf("GDBUS-UPOWER-DONE\n");
}

static void check_accounts(GDBusConnection *c) {
    const char *name = "org.freedesktop.Accounts";
    const char *root = "/org/freedesktop/Accounts";
    const char *iface = "org.freedesktop.Accounts";
    const char *user_iface = "org.freedesktop.Accounts.User";
    gboolean has = TRUE;
    if (name_has_owner(c, name, &has))
        printf("GDBUS-ACCOUNTS-ACTIVATABLE before=%d\n", has ? 1 : 0);
    GError *err = NULL;
    GVariant *r = call(c, name, root, iface, "ListCachedUsers", NULL,
                       G_VARIANT_TYPE("(ao)"), &err);
    if (!r) {
        failf("Accounts.ListCachedUsers name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    GVariant *users = NULL;
    g_variant_get(r, "(@ao)", &users);
    printf("GDBUS-ACCOUNTS cached=%zu\n", g_variant_n_children(users));
    if (g_variant_n_children(users) < 2)
        failf("Accounts did not list the real passwd users");
    g_variant_unref(users);
    g_variant_unref(r);

    r = call(c, name, root, iface, "FindUserByName",
             g_variant_new("(s)", "ferrum"), G_VARIANT_TYPE("(o)"), &err);
    if (!r) {
        failf("FindUserByName name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    const char *upath_raw = NULL;
    char upath_buf[256];
    g_variant_get(r, "(&o)", &upath_raw);
    snprintf(upath_buf, sizeof(upath_buf), "%s", upath_raw ? upath_raw : "");
    const char *upath = upath_buf;
    printf("GDBUS-ACCOUNTS-USER path=%s\n", upath);
    if (strcmp(upath, "/org/freedesktop/Accounts/User1000") != 0)
        failf("FindUserByName returned the wrong path");
    g_variant_unref(r);

    GVariant *dict = get_all(c, name, upath, user_iface, &err);
    if (!dict) {
        failf("Accounts User.GetAll name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    guint64 uid = 0;
    gboolean system = TRUE, locked = TRUE;
    const char *uname = "", *real = "", *home = "", *shell = "", *icon = "";
    g_variant_lookup(dict, "Uid", "t", &uid);
    g_variant_lookup(dict, "UserName", "&s", &uname);
    g_variant_lookup(dict, "RealName", "&s", &real);
    g_variant_lookup(dict, "HomeDirectory", "&s", &home);
    g_variant_lookup(dict, "Shell", "&s", &shell);
    g_variant_lookup(dict, "IconFile", "&s", &icon);
    g_variant_lookup(dict, "SystemAccount", "b", &system);
    g_variant_lookup(dict, "Locked", "b", &locked);
    printf("GDBUS-ACCOUNTS-PROPS uid=%llu user=%s real=%s home=%s shell=%s icon=%s system=%d locked=%d\n",
           (unsigned long long)uid, uname ? uname : "", real ? real : "",
           home ? home : "", shell ? shell : "", icon ? icon : "",
           system ? 1 : 0, locked ? 1 : 0);
    if (uid != 1000 || !uname || strcmp(uname, "ferrum") != 0 || system ||
        !home || strcmp(home, "/home/ferrum") != 0 || !shell ||
        strcmp(shell, "/bin/sh") != 0 || !icon || icon[0] != 0)
        failf("Accounts user properties are not the real passwd entry");
    g_variant_unref(dict);

    // A writable FFS2 preference store: write, read back, then clear.
    r = call(c, name, upath, user_iface, "SetEmail",
             g_variant_new("(s)", "ferrum@ferrum.invalid"), NULL, &err);
    if (!r) {
        failf("SetEmail name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        g_variant_unref(r);
        dict = get_all(c, name, upath, user_iface, &err);
        const char *email = "";
        if (dict)
            g_variant_lookup(dict, "Email", "&s", &email);
        printf("GDBUS-ACCOUNTS-EMAIL value=%s\n", email ? email : "");
        if (!dict || !email || strcmp(email, "ferrum@ferrum.invalid") != 0)
            failf("accountsservice state write did not persist");
        if (dict) g_variant_unref(dict);
        r = call(c, name, upath, user_iface, "SetEmail",
                 g_variant_new("(s)", ""), NULL, &err);
        if (r) g_variant_unref(r);
        else if (err) g_error_free(err);
    }

    // Rewrite the real passwd GECOS, read it back, and restore the seed.
    r = call(c, name, upath, user_iface, "SetRealName",
             g_variant_new("(s)", "Ferrum Probe"), NULL, &err);
    if (!r) {
        failf("SetRealName name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        g_variant_unref(r);
        dict = get_all(c, name, upath, user_iface, &err);
        const char *rn = "";
        if (dict)
            g_variant_lookup(dict, "RealName", "&s", &rn);
        printf("GDBUS-ACCOUNTS-REALNAME value=%s\n", rn ? rn : "");
        if (!dict || !rn || strcmp(rn, "Ferrum Probe") != 0)
            failf("SetRealName did not rewrite the FFS2 passwd");
        if (dict) g_variant_unref(dict);
        r = call(c, name, upath, user_iface, "SetRealName",
                 g_variant_new("(s)", "FerrumOS user"), NULL, &err);
        if (r) g_variant_unref(r);
        else if (err) g_error_free(err);
    }

    expect_remote_error(c, "accounts-password", name, upath, user_iface,
                        "SetPassword", g_variant_new("(ss)", "old", "new"),
                        "org.freedesktop.DBus.Error.NotSupported");
    expect_remote_error(c, "accounts-icon", name, upath, user_iface,
                        "SetIconFile", g_variant_new("(s)", "/no/such/avatar"),
                        "org.freedesktop.DBus.Error.InvalidArgs");
    expect_remote_error(c, "accounts-unknown", name, root, iface,
                        "FindUserByName", g_variant_new("(s)", "nobody-xyz"),
                        "org.freedesktop.Accounts.Error.Failed");
    printf("GDBUS-ACCOUNTS-DONE\n");
}

static GVariant *empty_dict(const GVariantType *type) {
    GVariantBuilder b;
    g_variant_builder_init(&b, type);
    return g_variant_builder_end(&b);
}

static GVariant *subject_user(guint32 uid) {
    GVariantBuilder b;
    g_variant_builder_init(&b, G_VARIANT_TYPE("a{sv}"));
    g_variant_builder_add(&b, "{sv}", "uid",
                          g_variant_new_uint32(uid));
    return g_variant_new("(s@a{sv})", "unix-user", g_variant_builder_end(&b));
}

static GVariant *subject_process(guint32 pid) {
    GVariantBuilder b;
    g_variant_builder_init(&b, G_VARIANT_TYPE("a{sv}"));
    g_variant_builder_add(&b, "{sv}", "pid",
                          g_variant_new_uint32(pid));
    return g_variant_new("(s@a{sv})", "unix-process", g_variant_builder_end(&b));
}

static gboolean check_auth_call(GDBusConnection *c, GVariant *subject,
                                const char *action, guint32 flags,
                                gboolean *authorized, gboolean *challenge,
                                const char *label) {
    GVariantBuilder d;
    g_variant_builder_init(&d, G_VARIANT_TYPE("a{ss}"));
    GError *err = NULL;
    GVariant *r = call(c, "org.freedesktop.PolicyKit1",
                       "/org/freedesktop/PolicyKit1/Authority",
                       "org.freedesktop.PolicyKit1.Authority",
                       "CheckAuthorization",
                       g_variant_new("(@(sa{sv})s@a{ss}us)", subject, action,
                                     g_variant_builder_end(&d), flags, ""),
                       G_VARIANT_TYPE("((bba{ss}))"), &err);
    if (!r) {
        failf("%s name=%s message=%s", label, remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
        return FALSE;
    }
    GVariant *details = NULL;
    g_variant_get(r, "((bb@a{ss}))", authorized, challenge, &details);
    printf("GDBUS-POLKIT %s authorized=%d challenge=%d\n", label,
           *authorized ? 1 : 0, *challenge ? 1 : 0);
    g_variant_unref(details);
    g_variant_unref(r);
    return TRUE;
}

static void check_polkit(GDBusConnection *c) {
    gboolean has = TRUE;
    if (name_has_owner(c, "org.freedesktop.PolicyKit1", &has))
        printf("GDBUS-POLKIT-ACTIVATABLE before=%d\n", has ? 1 : 0);
    GError *err = NULL;
    GVariant *r = call(c, "org.freedesktop.PolicyKit1",
                       "/org/freedesktop/PolicyKit1/Authority",
                       "org.freedesktop.PolicyKit1.Authority",
                       "EnumerateActions", g_variant_new("(s)", "C"),
                       G_VARIANT_TYPE("(a(ssssssuuua{ss}))"), &err);
    if (!r) {
        failf("EnumerateActions name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    GVariant *actions = NULL;
    g_variant_get(r, "(@a(ssssssuuua{ss}))", &actions);
    gsize na = g_variant_n_children(actions);
    printf("GDBUS-POLKIT-ACTIONS count=%zu\n", na);
    if (na < 10)
        failf("PolicyKit action catalog is too small");
    gboolean saw_login = FALSE, saw_nm = FALSE, saw_accounts = FALSE;
    for (gsize i = 0; i < na; i++) {
        GVariant *item = g_variant_get_child_value(actions, i);
        const char *id = NULL;
        g_variant_get_child(item, 0, "&s", &id);
        if (id && strcmp(id, "org.freedesktop.login1.power-off") == 0)
            saw_login = TRUE;
        if (id && strcmp(id, "org.freedesktop.NetworkManager.network-control") == 0)
            saw_nm = TRUE;
        if (id && strcmp(id, "org.freedesktop.accounts.user-administration") == 0)
            saw_accounts = TRUE;
        g_variant_unref(item);
    }
    if (!saw_login || !saw_nm || !saw_accounts)
        failf("PolicyKit catalog omitted a desktop action");
    g_variant_unref(actions);
    g_variant_unref(r);

    gboolean auth = FALSE, chal = TRUE;
    if (check_auth_call(c, subject_process((guint32)getpid()),
                        "org.freedesktop.NetworkManager.network-control", 0,
                        &auth, &chal, "process-root"))
        if (!auth || chal)
            failf("root process was not authorized for network-control");

    auth = TRUE;
    chal = FALSE;
    if (check_auth_call(c, subject_user(1000),
                        "org.freedesktop.accounts.change-own-user-data", 0,
                        &auth, &chal, "no-agent-self"))
        if (auth || !chal)
            failf("auth_self without an agent did not report a challenge");

    expect_remote_error(c, "polkit-unknown-action", "org.freedesktop.PolicyKit1",
                        "/org/freedesktop/PolicyKit1/Authority",
                        "org.freedesktop.PolicyKit1.Authority",
                        "CheckAuthorization",
                        g_variant_new("(@(sa{sv})s@a{ss}us)",
                                      subject_user(0),
                                      "org.freedesktop.NoSuchAction",
                                      empty_dict(G_VARIANT_TYPE("a{ss}")),
                                      0, ""),
                        "org.freedesktop.PolicyKit1.Error.Failed");
    printf("GDBUS-POLKIT-DONE\n");
}

static void check_colord(GDBusConnection *c) {
    gboolean has = TRUE;
    if (name_has_owner(c, "org.freedesktop.ColorManager", &has))
        printf("GDBUS-COLORD-ACTIVATABLE before=%d\n", has ? 1 : 0);
    GError *err = NULL;
    GVariant *r = call(c, "org.freedesktop.ColorManager",
                       "/org/freedesktop/ColorManager",
                       "org.freedesktop.ColorManager", "GetDevices", NULL,
                       G_VARIANT_TYPE("(ao)"), &err);
    if (!r) {
        failf("ColorManager.GetDevices name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    GVariant *devs = NULL;
    g_variant_get(r, "(@ao)", &devs);
    printf("GDBUS-COLORD devices=%zu\n", g_variant_n_children(devs));
    if (g_variant_n_children(devs) != 0)
        failf("ColorManager invented a colour device");
    g_variant_unref(devs);
    g_variant_unref(r);

    GVariant *dict = get_all(c, "org.freedesktop.ColorManager",
                             "/org/freedesktop/ColorManager",
                             "org.freedesktop.ColorManager", &err);
    if (!dict) {
        failf("ColorManager.GetAll name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        const char *ver = "";
        g_variant_lookup(dict, "DaemonVersion", "&s", &ver);
        printf("GDBUS-COLORD-PROPS version=%s\n", ver ? ver : "");
        if (!ver || !ver[0])
            failf("ColorManager has no version");
        g_variant_unref(dict);
    }
    expect_remote_error(c, "colord-find", "org.freedesktop.ColorManager",
                        "/org/freedesktop/ColorManager",
                        "org.freedesktop.ColorManager", "FindDeviceById",
                        g_variant_new("(s)", "no-such-device"),
                        "org.freedesktop.ColorManager.NotFound");
    printf("GDBUS-COLORD-DONE\n");
}

static void check_portal(GDBusConnection *s) {
    const char *name = "org.freedesktop.portal.Desktop";
    const char *path = "/org/freedesktop/portal/desktop";
    gboolean has = TRUE;
    if (name_has_owner(s, name, &has))
        printf("GDBUS-PORTAL-ACTIVATABLE before=%d\n", has ? 1 : 0);
    GError *err = NULL;
    GVariant *r = call(s, name, path, "org.freedesktop.portal.Settings",
                       "Read", g_variant_new("(ss)", "org.freedesktop.appearance",
                                             "color-scheme"),
                       G_VARIANT_TYPE("(v)"), &err);
    if (!r) {
        failf("Portal.Settings.Read name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
        return;
    }
    GVariant *v1 = NULL, *v2 = NULL;
    g_variant_get(r, "(v)", &v1);
    g_variant_get(v1, "v", &v2);
    guint32 scheme = g_variant_get_uint32(v2);
    printf("GDBUS-PORTAL color-scheme=%u\n", scheme);
    if (scheme != 1 && scheme != 2 && scheme != 0)
        failf("Portal color-scheme is outside the documented values");
    g_variant_unref(v2);
    g_variant_unref(v1);
    g_variant_unref(r);

    r = call(s, name, path, "org.freedesktop.portal.Settings", "ReadOne",
             g_variant_new("(ss)", "org.gnome.desktop.interface", "gtk-theme"),
             G_VARIANT_TYPE("(v)"), &err);
    if (!r) {
        failf("Portal.Settings.ReadOne name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        GVariant *v = NULL;
        g_variant_get(r, "(v)", &v);
        const char *theme = g_variant_get_string(v, NULL);
        printf("GDBUS-PORTAL-GTK theme=%s\n", theme ? theme : "");
        if (!theme || !theme[0])
            failf("Portal gtk-theme is empty");
        g_variant_unref(v);
        g_variant_unref(r);
    }

    const char *namespaces[1] = {""};
    GVariant *na = g_variant_new_strv(namespaces, 1);
    r = call(s, name, path, "org.freedesktop.portal.Settings", "ReadAll",
             g_variant_new("(@as)", na), G_VARIANT_TYPE("(a{sa{sv}})"), &err);
    if (!r) {
        failf("Portal.Settings.ReadAll name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        GVariant *all = NULL;
        g_variant_get(r, "(@a{sa{sv}})", &all);
        printf("GDBUS-PORTAL-READALL namespaces=%zu\n",
               g_variant_n_children(all));
        if (g_variant_n_children(all) != 2)
            failf("Portal ReadAll did not return both implemented namespaces");
        g_variant_unref(all);
        g_variant_unref(r);
    }

    expect_remote_error(s, "portal-unknown-key", name, path,
                        "org.freedesktop.portal.Settings", "ReadOne",
                        g_variant_new("(ss)", "org.example.unknown", "key"),
                        "org.freedesktop.portal.Error.NotFound");

    r = call(s, name, path, "org.freedesktop.portal.NetworkMonitor",
             "GetAvailable", NULL, G_VARIANT_TYPE("(b)"), &err);
    if (!r) {
        failf("Portal.GetAvailable name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        gboolean avail = FALSE;
        g_variant_get(r, "(b)", &avail);
        printf("GDBUS-PORTAL-AVAILABLE available=%d\n", avail ? 1 : 0);
        if (!avail)
            failf("Portal NetworkMonitor says no network with a live lease");
        g_variant_unref(r);
    }
    r = call(s, name, path, "org.freedesktop.portal.NetworkMonitor",
             "GetConnectivity", NULL, G_VARIANT_TYPE("(u)"), &err);
    if (!r) {
        failf("Portal.GetConnectivity name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err) g_error_free(err);
    } else {
        guint32 conn = 0;
        g_variant_get(r, "(u)", &conn);
        printf("GDBUS-PORTAL-CONNECTIVITY value=%u\n", conn);
        if (conn != 2)
            failf("Portal connectivity is not the documented limited value");
        g_variant_unref(r);
    }

    // Interfaces that need a compositor screencopy/file-dialog backend are
    // not advertised; the call must fail honestly rather than succeed.
    expect_remote_error(s, "portal-screenshot", name, path,
                        "org.freedesktop.portal.Screenshot", "Screenshot",
                        g_variant_new("(s@a{sv})", "",
                                      empty_dict(G_VARIANT_TYPE("a{sv}"))),
                        "org.freedesktop.DBus.Error.UnknownInterface");
    expect_remote_error(s, "portal-filechooser", name, path,
                        "org.freedesktop.portal.FileChooser", "OpenFile",
                        g_variant_new("(ss@a{sv})", "", "",
                                      empty_dict(G_VARIANT_TYPE("a{sv}"))),
                        "org.freedesktop.DBus.Error.UnknownInterface");
    printf("GDBUS-PORTAL-DONE\n");
}

static void check_session_bus(const char *session_address,
                              GDBusConnection *system) {
    GDBusConnection *s = open_bus(session_address, "session");
    if (!s)
        return;

    GError *err = NULL;
    GVariant *r = call(s, "org.freedesktop.DBus", "/org/freedesktop/DBus",
                       "org.freedesktop.DBus", "ListNames", NULL,
                       G_VARIANT_TYPE("(as)"), &err);
    gboolean has_bus = FALSE;
    if (!r) {
        failf("session ListNames name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
    } else {
        GVariant *arr = NULL;
        g_variant_get(r, "(@as)", &arr);
        for (gsize i = 0; i < g_variant_n_children(arr); i++) {
            GVariant *v = g_variant_get_child_value(arr, i);
            const char *n = g_variant_get_string(v, NULL);
            if (strcmp(n, "org.freedesktop.DBus") == 0)
                has_bus = TRUE;
            g_variant_unref(v);
        }
        printf("GDBUS-SESSION names=%zu bus=%d\n",
               g_variant_n_children(arr), has_bus ? 1 : 0);
        g_variant_unref(arr);
        g_variant_unref(r);
    }
    if (!has_bus)
        failf("session bus ListNames omitted org.freedesktop.DBus");

    check_portal(s);

    request_name_ok(s, "org.ferrum.GdbusSession");
    gboolean on_session = FALSE, on_system = FALSE;
    if (name_has_owner(s, "org.ferrum.GdbusSession", &on_session))
        printf("GDBUS-SESSION own=%d\n", on_session ? 1 : 0);
    if (system && name_has_owner(system, "org.ferrum.GdbusSession", &on_system))
        printf("GDBUS-ISOLATION system-sees-session-name=%d\n",
               on_system ? 1 : 0);
    if (!on_session)
        failf("session bus does not own the requested name");
    if (on_system)
        failf("session-bus name leaked onto the system bus");

    // Auto-start the same fixture on the session bus.  Its activation file
    // lives in /disk/etc/dbus-1/services.
    gboolean has = TRUE;
    if (name_has_owner(s, TEST_NAME, &has))
        printf("GDBUS-SESSION-ACTIVATABLE before=%d\n", has ? 1 : 0);
    if (has)
        failf("session test service was already running");
    err = NULL;
    r = call(s, TEST_NAME, TEST_PATH, TEST_IFACE, "Echo",
             g_variant_new("(s)", "session-activated"), G_VARIANT_TYPE("(s)"),
             &err);
    if (!r) {
        failf("session activation Echo name=%s message=%s", remote_name(err),
              err ? err->message : "?");
        if (err)
            g_error_free(err);
    } else {
        const char *echo = NULL;
        g_variant_get(r, "(&s)", &echo);
        printf("GDBUS-SESSION-ACTIVATION echo=%s\n", echo ? echo : "?");
        if (!echo || strcmp(echo, "session-activated") != 0)
            failf("session activation reply mismatch");
        g_variant_unref(r);
    }
    g_dbus_connection_flush_sync(s, NULL, NULL);
    g_object_unref(s);
}

static void check_session_portal(const char *session_address) {
    GDBusConnection *s = open_bus(session_address, "session");
    if (!s)
        return;
    check_portal(s);
    g_dbus_connection_flush_sync(s, NULL, NULL);
    g_object_unref(s);
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    printf("GDBUS-START mode=%s\n", argc >= 2 ? argv[1] : "?");
    if (argc >= 3 && strcmp(argv[1], "hello") == 0) {
        GDBusConnection *c = open_bus(argv[2], "debug");
        if (!c)
            return 1;
        g_dbus_connection_flush_sync(c, NULL, NULL);
        printf("GDBUS-DONE failures=%d\n", failures);
        g_object_unref(c);
        return failures == 0 ? 0 : 1;
    }
    if (argc >= 4 && strcmp(argv[1], "desktop") == 0) {
        GDBusConnection *system = open_bus(argv[2], "system");
        if (!system)
            return 1;
        check_networkmanager(system);
        check_upower(system);
        check_accounts(system);
        check_polkit(system);
        check_colord(system);
        g_dbus_connection_flush_sync(system, NULL, NULL);
        g_object_unref(system);
        check_session_portal(argv[3]);
        printf("GDBUS-DONE failures=%d\n", failures);
        return failures == 0 ? 0 : 1;
    }
    if (argc < 4) {
        fprintf(stderr,
                "usage: gdbus-probe main SYSTEM_ADDRESS SESSION_ADDRESS "
                "[SESSION_ID] | desktop SYSTEM_ADDRESS SESSION_ADDRESS\n");
        return 2;
    }
    const char *system_address = argv[2];
    const char *session_address = argv[3];
    const char *session_id = argc >= 5 ? argv[4] : NULL;

    GDBusConnection *system = open_bus(system_address, "system");
    if (!system)
        return 1;

    check_policy(system);
    check_autostart(system);
    check_fd_reply_and_signal(system);
    check_match_filters(system);
    check_monitor(system);
    check_receive_policy(system, NULL);
    check_network(system);
    check_settings(system);
    check_login1(system, session_id);
    check_can_power(system);
    check_session_bus(session_address, system);

    g_dbus_connection_flush_sync(system, NULL, NULL);
    // Let the broker flush the allowed signal before the monitor's deadline.
    g_usleep(500000);
    printf("GDBUS-DONE failures=%d\n", failures);
    fflush(stdout);
    g_object_unref(system);
    return failures == 0 ? 0 : 1;
}
