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
    if (argc < 4) {
        fprintf(stderr,
                "usage: gdbus-probe main SYSTEM_ADDRESS SESSION_ADDRESS "
                "[SESSION_ID]\n");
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
