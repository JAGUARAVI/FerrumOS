/*
 * libdbus_probe: a real libdbus-1 client used by tests/dbus/dbus_full_test.py.
 *
 * It is compiled against the host's libdbus-1 development package and runs in
 * the guest through the FerrumOS Linux ABI with the real libdbus-1.so.3.
 * Every mode prints a stable, machine-checkable line so the serial transcript
 * is the evidence (no host-side bus is involved).
 *
 * Modes:
 *   hello
 *   serve <name>
 *   monitor <interface> <member> <timeout_ms>
 *   call <dest> <path> <iface> <member> [string-arg]
 *   props <dest> <path> <iface> <property>
 *   start <name>
 *   list
 *   owner <name>
 *   notify
 *
 * Exit status is 0 only when the requested operation completed and the
 * printed lines say so.
 */
#include <dbus/dbus.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define NOTIFY_NAME "org.freedesktop.Notifications"
#define NOTIFY_PATH "/org/freedesktop/Notifications"
#define NOTIFY_IFACE "org.freedesktop.Notifications"

static void fail(const char *what, DBusError *err) {
    fprintf(stderr, "LIBDBUS-FAIL %s", what);
    if (err && dbus_error_is_set(err))
        fprintf(stderr, " name=%s message=%s", err->name, err->message);
    fprintf(stderr, "\n");
    fflush(stderr);
    exit(1);
}

static DBusConnection *connect_bus(void) {
    const char *addr = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (!addr) {
        fprintf(stderr, "LIBDBUS-FAIL no DBUS_SESSION_BUS_ADDRESS\n");
        exit(1);
    }
    DBusError err;
    dbus_error_init(&err);
    DBusConnection *c = dbus_connection_open_private(addr, &err);
    if (!c)
        fail("open", &err);
    if (!dbus_bus_register(c, &err))
        fail("register", &err);
    dbus_connection_set_exit_on_disconnect(c, FALSE);
    printf("LIBDBUS-HELLO unique=%s\n", dbus_bus_get_unique_name(c));
    fflush(stdout);
    return c;
}

static void print_basic(DBusMessageIter *it) {
    int t = dbus_message_iter_get_arg_type(it);
    switch (t) {
    case DBUS_TYPE_STRING: {
        const char *s;
        dbus_message_iter_get_basic(it, &s);
        printf("s:%s", s);
        break;
    }
    case DBUS_TYPE_OBJECT_PATH: {
        const char *s;
        dbus_message_iter_get_basic(it, &s);
        printf("o:%s", s);
        break;
    }
    case DBUS_TYPE_SIGNATURE: {
        const char *s;
        dbus_message_iter_get_basic(it, &s);
        printf("g:%s", s);
        break;
    }
    case DBUS_TYPE_UINT32: {
        dbus_uint32_t v;
        dbus_message_iter_get_basic(it, &v);
        printf("u:%u", (unsigned)v);
        break;
    }
    case DBUS_TYPE_INT32: {
        dbus_int32_t v;
        dbus_message_iter_get_basic(it, &v);
        printf("i:%d", (int)v);
        break;
    }
    case DBUS_TYPE_UINT64: {
        dbus_uint64_t v;
        dbus_message_iter_get_basic(it, &v);
        printf("t:%llu", (unsigned long long)v);
        break;
    }
    case DBUS_TYPE_BOOLEAN: {
        dbus_bool_t v;
        dbus_message_iter_get_basic(it, &v);
        printf("b:%d", v ? 1 : 0);
        break;
    }
    case DBUS_TYPE_VARIANT: {
        DBusMessageIter sub;
        dbus_message_iter_recurse(it, &sub);
        printf("v<%s>(", dbus_message_iter_get_signature(&sub));
        int first = 1;
        while (dbus_message_iter_get_arg_type(&sub) != DBUS_TYPE_INVALID) {
            if (!first)
                printf(",");
            print_basic(&sub);
            first = 0;
            dbus_message_iter_next(&sub);
        }
        printf(")");
        break;
    }
    case DBUS_TYPE_ARRAY: {
        DBusMessageIter sub;
        dbus_message_iter_recurse(it, &sub);
        printf("[");
        int first = 1;
        while (dbus_message_iter_get_arg_type(&sub) != DBUS_TYPE_INVALID) {
            if (!first)
                printf(",");
            print_basic(&sub);
            first = 0;
            dbus_message_iter_next(&sub);
        }
        printf("]");
        break;
    }
    case DBUS_TYPE_STRUCT:
    case DBUS_TYPE_DICT_ENTRY: {
        DBusMessageIter sub;
        dbus_message_iter_recurse(it, &sub);
        printf("(");
        int first = 1;
        while (dbus_message_iter_get_arg_type(&sub) != DBUS_TYPE_INVALID) {
            if (!first)
                printf(",");
            print_basic(&sub);
            first = 0;
            dbus_message_iter_next(&sub);
        }
        printf(")");
        break;
    }
    default:
        printf("?%c", t);
        break;
    }
}

static void print_message_body(DBusMessage *m) {
    DBusMessageIter it;
    if (!dbus_message_iter_init(m, &it)) {
        printf("()");
        return;
    }
    printf("(");
    int first = 1;
    do {
        if (!first)
            printf(",");
        print_basic(&it);
        first = 0;
    } while (dbus_message_iter_next(&it));
    printf(")");
}

static DBusHandlerResult emit_cb(DBusConnection *c, DBusMessage *m,
                                 void *user_data) {
    (void)user_data;
    if (dbus_message_is_method_call(m, "org.ferrum.Libdbus", "Emit")) {
        const char *s = "";
        dbus_message_get_args(m, NULL, DBUS_TYPE_STRING, &s, DBUS_TYPE_INVALID);
        DBusMessage *sig = dbus_message_new_signal("/org/ferrum/Libdbus",
                                                   "org.ferrum.Libdbus", "Pinged");
        dbus_message_append_args(sig, DBUS_TYPE_STRING, &s, DBUS_TYPE_INVALID);
        dbus_connection_send(c, sig, NULL);
        dbus_connection_flush(c);
        dbus_message_unref(sig);
        DBusMessage *r = dbus_message_new_method_return(m);
        dbus_connection_send(c, r, NULL);
        dbus_connection_flush(c);
        dbus_message_unref(r);
        printf("LIBDBUS-EMIT body=%s\n", s);
        fflush(stdout);
        return DBUS_HANDLER_RESULT_HANDLED;
    }
    if (dbus_message_is_method_call(m, "org.ferrum.Libdbus", "Who")) {
        DBusMessage *r = dbus_message_new_method_return(m);
        const char *u = dbus_bus_get_unique_name(c);
        dbus_message_append_args(r, DBUS_TYPE_STRING, &u, DBUS_TYPE_INVALID);
        dbus_connection_send(c, r, NULL);
        dbus_connection_flush(c);
        dbus_message_unref(r);
        return DBUS_HANDLER_RESULT_HANDLED;
    }
    if (dbus_message_is_method_call(m, "org.ferrum.Libdbus", "Fail")) {
        DBusMessage *e = dbus_message_new_error(m, "org.ferrum.Libdbus.Error.Boom",
                                                "requested failure");
        dbus_connection_send(c, e, NULL);
        dbus_connection_flush(c);
        dbus_message_unref(e);
        return DBUS_HANDLER_RESULT_HANDLED;
    }
    if (dbus_message_is_method_call(m, "org.ferrum.Libdbus", "Quit")) {
        DBusMessage *r = dbus_message_new_method_return(m);
        dbus_connection_send(c, r, NULL);
        dbus_connection_flush(c);
        dbus_message_unref(r);
        printf("LIBDBUS-SERVE-EXIT\n");
        fflush(stdout);
        exit(0);
    }
    return DBUS_HANDLER_RESULT_NOT_YET_HANDLED;
}

static int mode_serve(DBusConnection *c, const char *name) {
    DBusError err;
    dbus_error_init(&err);
    int r = dbus_bus_request_name(c, name, DBUS_NAME_FLAG_DO_NOT_QUEUE, &err);
    if (dbus_error_is_set(&err))
        fail("RequestName", &err);
    printf("LIBDBUS-NAME name=%s result=%d\n", name, r);
    fflush(stdout);
    if (r != DBUS_REQUEST_NAME_REPLY_PRIMARY_OWNER &&
        r != DBUS_REQUEST_NAME_REPLY_ALREADY_OWNER)
        return 1;
    DBusObjectPathVTable vtable;
    memset(&vtable, 0, sizeof(vtable));
    vtable.message_function = emit_cb;
    if (!dbus_connection_register_object_path(c, "/org/ferrum/Libdbus", &vtable, NULL))
        fail("register-object-path", NULL);
    printf("LIBDBUS-SERVE-READY name=%s\n", name);
    fflush(stdout);
    for (;;) {
        if (!dbus_connection_read_write_dispatch(c, 1000))
            return 1;
    }
}

static int wait_notify_signal(DBusConnection *c, const char *member,
                              dbus_uint32_t expect_id,
                              dbus_uint32_t expect_reason,
                              const char *expect_action) {
    int deadline_ms = 15000;
    while (deadline_ms > 0) {
        if (!dbus_connection_read_write(c, 100))
            return 1;
        DBusMessage *m;
        while ((m = dbus_connection_pop_message(c)) != NULL) {
            if (dbus_message_is_signal(m, NOTIFY_IFACE, member)) {
                DBusError err;
                dbus_error_init(&err);
                if (strcmp(member, "NotificationClosed") == 0) {
                    dbus_uint32_t id = 0, reason = 0;
                    if (dbus_message_get_args(m, &err, DBUS_TYPE_UINT32, &id,
                                              DBUS_TYPE_UINT32, &reason,
                                              DBUS_TYPE_INVALID)) {
                        printf("LIBDBUS-NOTIFY-CLOSED id=%u reason=%u\n",
                               (unsigned)id, (unsigned)reason);
                        fflush(stdout);
                        int ok = id == expect_id && reason == expect_reason;
                        dbus_message_unref(m);
                        return ok ? 0 : 4;
                    }
                } else {
                    dbus_uint32_t id = 0;
                    const char *key = "";
                    if (dbus_message_get_args(m, &err, DBUS_TYPE_UINT32, &id,
                                              DBUS_TYPE_STRING, &key,
                                              DBUS_TYPE_INVALID)) {
                        printf("LIBDBUS-NOTIFY-ACTION id=%u key=%s\n",
                               (unsigned)id, key);
                        fflush(stdout);
                        int ok = id == expect_id &&
                                 (expect_action == NULL ||
                                  strcmp(key, expect_action) == 0);
                        dbus_message_unref(m);
                        return ok ? 0 : 5;
                    }
                }
                if (dbus_error_is_set(&err))
                    dbus_error_free(&err);
            }
            dbus_message_unref(m);
        }
        deadline_ms -= 100;
    }
    printf("LIBDBUS-NOTIFY-SIGNAL-TIMEOUT member=%s\n", member);
    fflush(stdout);
    return 2;
}

static int wait_signal(DBusConnection *c, const char *iface, const char *member,
                       int timeout_ms) {
    long deadline_ms = timeout_ms;
    while (deadline_ms > 0) {
        if (!dbus_connection_read_write(c, 100))
            return 1;
        DBusMessage *m;
        while ((m = dbus_connection_pop_message(c)) != NULL) {
            if (dbus_message_get_type(m) == DBUS_MESSAGE_TYPE_SIGNAL &&
                (iface[0] == '\0' ||
                 (dbus_message_get_interface(m) &&
                  strcmp(dbus_message_get_interface(m), iface) == 0)) &&
                (member[0] == '\0' ||
                 (dbus_message_get_member(m) &&
                  strcmp(dbus_message_get_member(m), member) == 0))) {
                printf("LIBDBUS-SIGNAL iface=%s member=%s path=%s serial=%u sender=%s body=",
                       dbus_message_get_interface(m), dbus_message_get_member(m),
                       dbus_message_get_path(m), dbus_message_get_serial(m),
                       dbus_message_get_sender(m) ? dbus_message_get_sender(m) : "-");
                print_message_body(m);
                printf("\n");
                fflush(stdout);
                dbus_message_unref(m);
                return 0;
            }
            dbus_message_unref(m);
        }
        deadline_ms -= 100;
    }
    printf("LIBDBUS-TIMEOUT iface=%s member=%s\n", iface, member);
    fflush(stdout);
    return 2;
}

static int mode_monitor(DBusConnection *c, const char *iface, const char *member,
                        int timeout_ms) {
    char rule[512];
    snprintf(rule, sizeof(rule),
             "type='signal',interface='%s'%s%s%s", iface,
             member[0] ? ",member='" : "", member, member[0] ? "'" : "");
    DBusError err;
    dbus_error_init(&err);
    dbus_bus_add_match(c, rule, &err);
    if (dbus_error_is_set(&err))
        fail("AddMatch", &err);
    dbus_connection_flush(c);
    printf("LIBDBUS-MONITOR-READY rule=%s\n", rule);
    fflush(stdout);
    return wait_signal(c, iface, member, timeout_ms);
}

static int mode_call(DBusConnection *c, int argc, char **argv) {
    if (argc < 5) {
        fprintf(stderr, "call needs dest path iface member\n");
        return 2;
    }
    DBusMessage *m = dbus_message_new_method_call(argv[1], argv[2], argv[3], argv[4]);
    if (!m)
        fail("new-method-call", NULL);
    if (argc > 5) {
        const char *s = argv[5];
        dbus_message_append_args(m, DBUS_TYPE_STRING, &s, DBUS_TYPE_INVALID);
    }
    DBusError err;
    dbus_error_init(&err);
    DBusMessage *r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("call", &err);
    if (dbus_message_get_type(r) == DBUS_MESSAGE_TYPE_ERROR) {
        const char *text = "";
        dbus_message_get_args(r, NULL, DBUS_TYPE_STRING, &text, DBUS_TYPE_INVALID);
        printf("LIBDBUS-ERROR name=%s message=%s\n", dbus_message_get_error_name(r),
               text);
        fflush(stdout);
        dbus_message_unref(r);
        dbus_message_unref(m);
        return 3;
    }
    printf("LIBDBUS-REPLY serial=%u signature=%s body=", dbus_message_get_serial(r),
           dbus_message_get_signature(r));
    print_message_body(r);
    printf("\n");
    fflush(stdout);
    dbus_message_unref(r);
    dbus_message_unref(m);
    return 0;
}

static int mode_props(DBusConnection *c, const char *dest, const char *path,
                      const char *iface, const char *prop) {
    DBusMessage *m = dbus_message_new_method_call(
        dest, path, "org.freedesktop.DBus.Properties", "Get");
    dbus_message_append_args(m, DBUS_TYPE_STRING, &iface, DBUS_TYPE_STRING, &prop,
                             DBUS_TYPE_INVALID);
    DBusError err;
    dbus_error_init(&err);
    DBusMessage *r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("Properties.Get", &err);
    if (dbus_message_get_type(r) == DBUS_MESSAGE_TYPE_ERROR) {
        printf("LIBDBUS-PROPS-ERROR name=%s\n", dbus_message_get_error_name(r));
        fflush(stdout);
        dbus_message_unref(r);
        dbus_message_unref(m);
        return 3;
    }
    printf("LIBDBUS-PROPS iface=%s prop=%s signature=%s body=", iface, prop,
           dbus_message_get_signature(r));
    print_message_body(r);
    printf("\n");
    fflush(stdout);
    dbus_message_unref(r);
    dbus_message_unref(m);
    return 0;
}

static int mode_start(DBusConnection *c, const char *name) {
    DBusMessage *m = dbus_message_new_method_call(
        "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
        "StartServiceByName");
    dbus_uint32_t flags = 0;
    dbus_message_append_args(m, DBUS_TYPE_STRING, &name, DBUS_TYPE_UINT32, &flags,
                             DBUS_TYPE_INVALID);
    DBusError err;
    dbus_error_init(&err);
    DBusMessage *r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("StartServiceByName", &err);
    dbus_uint32_t result = 0;
    if (!dbus_message_get_args(r, &err, DBUS_TYPE_UINT32, &result, DBUS_TYPE_INVALID))
        fail("StartServiceByName reply", &err);
    printf("LIBDBUS-START name=%s result=%u\n", name, (unsigned)result);
    fflush(stdout);
    dbus_message_unref(r);
    dbus_message_unref(m);
    return 0;
}

static int mode_list(DBusConnection *c) {
    DBusMessage *m = dbus_message_new_method_call(
        "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
        "ListNames");
    DBusError err;
    dbus_error_init(&err);
    DBusMessage *r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("ListNames", &err);
    DBusMessageIter it, sub;
    if (!dbus_message_iter_init(r, &it) ||
        dbus_message_iter_get_arg_type(&it) != DBUS_TYPE_ARRAY)
        fail("ListNames reply", NULL);
    dbus_message_iter_recurse(&it, &sub);
    printf("LIBDBUS-LIST");
    while (dbus_message_iter_get_arg_type(&sub) != DBUS_TYPE_INVALID) {
        const char *s;
        dbus_message_iter_get_basic(&sub, &s);
        printf(" %s", s);
        dbus_message_iter_next(&sub);
    }
    printf("\n");
    fflush(stdout);
    dbus_message_unref(r);
    dbus_message_unref(m);
    return 0;
}

static int mode_owner(DBusConnection *c, const char *name) {
    DBusMessage *m = dbus_message_new_method_call(
        "org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus",
        "GetNameOwner");
    dbus_message_append_args(m, DBUS_TYPE_STRING, &name, DBUS_TYPE_INVALID);
    DBusError err;
    dbus_error_init(&err);
    DBusMessage *r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("GetNameOwner", &err);
    const char *owner = "";
    if (!dbus_message_get_args(r, &err, DBUS_TYPE_STRING, &owner, DBUS_TYPE_INVALID))
        fail("GetNameOwner reply", &err);
    printf("LIBDBUS-OWNER name=%s owner=%s\n", name, owner);
    fflush(stdout);
    dbus_message_unref(r);
    dbus_message_unref(m);
    return 0;
}

static void add_match(DBusConnection *c, const char *rule) {
    DBusError err;
    dbus_error_init(&err);
    dbus_bus_add_match(c, rule, &err);
    if (dbus_error_is_set(&err))
        fail("AddMatch", &err);
    dbus_connection_flush(c);
}

static int mode_notify(DBusConnection *c) {
    DBusError err;
    dbus_error_init(&err);
    add_match(c, "type='signal',interface='" NOTIFY_IFACE "',member='NotificationClosed'");
    add_match(c, "type='signal',interface='" NOTIFY_IFACE "',member='ActionInvoked'");

    DBusMessage *m = dbus_message_new_method_call(NOTIFY_NAME, NOTIFY_PATH,
                                                  NOTIFY_IFACE, "GetServerInformation");
    DBusMessage *r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("GetServerInformation", &err);
    printf("LIBDBUS-NOTIFY-SERVER signature=%s body=", dbus_message_get_signature(r));
    print_message_body(r);
    printf("\n");
    dbus_message_unref(r);
    dbus_message_unref(m);

    m = dbus_message_new_method_call(NOTIFY_NAME, NOTIFY_PATH, NOTIFY_IFACE,
                                     "GetCapabilities");
    r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("GetCapabilities", &err);
    printf("LIBDBUS-NOTIFY-CAPS signature=%s body=", dbus_message_get_signature(r));
    print_message_body(r);
    printf("\n");
    dbus_message_unref(r);
    dbus_message_unref(m);

    m = dbus_message_new_method_call(NOTIFY_NAME, NOTIFY_PATH,
                                     "org.freedesktop.DBus.Properties", "Get");
    const char *piface = NOTIFY_IFACE;
    const char *prop = "ServerInformation";
    dbus_message_append_args(m, DBUS_TYPE_STRING, &piface, DBUS_TYPE_STRING, &prop,
                             DBUS_TYPE_INVALID);
    r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("Properties.Get(ServerInformation)", &err);
    printf("LIBDBUS-NOTIFY-PROP signature=%s body=", dbus_message_get_signature(r));
    print_message_body(r);
    printf("\n");
    dbus_message_unref(r);
    dbus_message_unref(m);

    m = dbus_message_new_method_call(NOTIFY_NAME, NOTIFY_PATH,
                                     "org.freedesktop.DBus.ObjectManager",
                                     "GetManagedObjects");
    r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("GetManagedObjects", &err);
    printf("LIBDBUS-NOTIFY-OM signature=%s\n", dbus_message_get_signature(r));
    dbus_message_unref(r);
    dbus_message_unref(m);

    m = dbus_message_new_method_call(NOTIFY_NAME, NOTIFY_PATH, NOTIFY_IFACE, "Notify");
    const char *app = "libdbus-probe";
    dbus_uint32_t replaces = 0;
    const char *icon = "";
    const char *summary = "libdbus notification";
    const char *body = "hello from the real libdbus-1.so";
    DBusMessageIter it, arr, dict;
    dbus_message_iter_init_append(m, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &app);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &replaces);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &icon);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &summary);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &body);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "s", &arr);
    const char *k1 = "default";
    const char *l1 = "Open";
    dbus_message_iter_append_basic(&arr, DBUS_TYPE_STRING, &k1);
    dbus_message_iter_append_basic(&arr, DBUS_TYPE_STRING, &l1);
    dbus_message_iter_close_container(&it, &arr);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    dbus_message_iter_close_container(&it, &dict);
    dbus_int32_t expire = 0;
    dbus_message_iter_append_basic(&it, DBUS_TYPE_INT32, &expire);
    r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("Notify", &err);
    dbus_uint32_t id = 0;
    if (!dbus_message_get_args(r, &err, DBUS_TYPE_UINT32, &id, DBUS_TYPE_INVALID))
        fail("Notify reply", &err);
    printf("LIBDBUS-NOTIFY id=%u\n", (unsigned)id);
    fflush(stdout);
    dbus_message_unref(r);
    dbus_message_unref(m);

    m = dbus_message_new_method_call(NOTIFY_NAME, NOTIFY_PATH, NOTIFY_IFACE,
                                     "CloseNotification");
    dbus_message_append_args(m, DBUS_TYPE_UINT32, &id, DBUS_TYPE_INVALID);
    r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("CloseNotification", &err);
    dbus_message_unref(r);
    dbus_message_unref(m);
    if (wait_notify_signal(c, "NotificationClosed", id, 3, NULL) != 0)
        return 4;

    /* Second notification: prove ActionInvoked through the explicit control
     * path a desktop UI would use, then close it. */
    m = dbus_message_new_method_call(NOTIFY_NAME, NOTIFY_PATH, NOTIFY_IFACE, "Notify");
    r = NULL;
    dbus_message_iter_init_append(m, &it);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &app);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_UINT32, &replaces);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &icon);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &summary);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_STRING, &body);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "s", &arr);
    dbus_message_iter_append_basic(&arr, DBUS_TYPE_STRING, &k1);
    dbus_message_iter_append_basic(&arr, DBUS_TYPE_STRING, &l1);
    dbus_message_iter_close_container(&it, &arr);
    dbus_message_iter_open_container(&it, DBUS_TYPE_ARRAY, "{sv}", &dict);
    dbus_message_iter_close_container(&it, &dict);
    dbus_message_iter_append_basic(&it, DBUS_TYPE_INT32, &expire);
    r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("Notify(2)", &err);
    if (!dbus_message_get_args(r, &err, DBUS_TYPE_UINT32, &id, DBUS_TYPE_INVALID))
        fail("Notify(2) reply", &err);
    dbus_message_unref(r);
    dbus_message_unref(m);
    printf("LIBDBUS-NOTIFY2 id=%u\n", (unsigned)id);
    fflush(stdout);

    m = dbus_message_new_method_call(NOTIFY_NAME, NOTIFY_PATH,
                                     "org.ferrum.Notifications1", "InvokeAction");
    const char *invoke = "default";
    dbus_message_append_args(m, DBUS_TYPE_UINT32, &id, DBUS_TYPE_STRING, &invoke,
                             DBUS_TYPE_INVALID);
    r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("InvokeAction", &err);
    dbus_message_unref(r);
    dbus_message_unref(m);
    if (wait_notify_signal(c, "ActionInvoked", id, 0, "default") != 0)
        return 5;

    m = dbus_message_new_method_call(NOTIFY_NAME, NOTIFY_PATH, NOTIFY_IFACE,
                                     "CloseNotification");
    dbus_message_append_args(m, DBUS_TYPE_UINT32, &id, DBUS_TYPE_INVALID);
    r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r)
        fail("CloseNotification(2)", &err);
    dbus_message_unref(r);
    dbus_message_unref(m);
    if (wait_notify_signal(c, "NotificationClosed", id, 3, NULL) != 0)
        return 6;

    /* Read-only property enforcement is part of the Properties contract. */
    m = dbus_message_new_method_call(NOTIFY_NAME, NOTIFY_PATH,
                                     "org.freedesktop.DBus.Properties", "Set");
    const char *prop2 = "Capabilities";
    DBusMessageIter setit, var;
    dbus_message_iter_init_append(m, &setit);
    dbus_message_iter_append_basic(&setit, DBUS_TYPE_STRING, &piface);
    dbus_message_iter_append_basic(&setit, DBUS_TYPE_STRING, &prop2);
    dbus_message_iter_open_container(&setit, DBUS_TYPE_VARIANT, "as", &var);
    dbus_message_iter_open_container(&var, DBUS_TYPE_ARRAY, "s", &arr);
    dbus_message_iter_close_container(&var, &arr);
    dbus_message_iter_close_container(&setit, &var);
    r = dbus_connection_send_with_reply_and_block(c, m, 120000, &err);
    if (!r) {
        /* libdbus returns NULL with DBusError set for a method error. */
        printf("LIBDBUS-NOTIFY-SET type=3 error=%s\n",
               dbus_error_is_set(&err) && err.name ? err.name : "-");
        fflush(stdout);
        if (dbus_error_is_set(&err))
            dbus_error_free(&err);
        dbus_message_unref(m);
    } else {
        printf("LIBDBUS-NOTIFY-SET type=%d error=%s\n",
               dbus_message_get_type(r),
               dbus_message_get_error_name(r) ? dbus_message_get_error_name(r) : "-");
        fflush(stdout);
        dbus_message_unref(r);
        dbus_message_unref(m);
    }

    printf("LIBDBUS-NOTIFY-DONE\n");
    fflush(stdout);
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: libdbus-probe MODE ...\n");
        return 2;
    }
    DBusConnection *c = connect_bus();
    const char *mode = argv[1];
    int rc;
    if (strcmp(mode, "hello") == 0) {
        rc = 0;
    } else if (strcmp(mode, "serve") == 0 && argc >= 3) {
        rc = mode_serve(c, argv[2]);
    } else if (strcmp(mode, "monitor") == 0 && argc >= 4) {
        int timeout = argc >= 5 ? atoi(argv[4]) : 30000;
        rc = mode_monitor(c, argv[2], argv[3], timeout);
    } else if (strcmp(mode, "call") == 0) {
        rc = mode_call(c, argc - 1, argv + 1);
    } else if (strcmp(mode, "props") == 0 && argc >= 6) {
        rc = mode_props(c, argv[2], argv[3], argv[4], argv[5]);
    } else if (strcmp(mode, "start") == 0 && argc >= 3) {
        rc = mode_start(c, argv[2]);
    } else if (strcmp(mode, "list") == 0) {
        rc = mode_list(c);
    } else if (strcmp(mode, "owner") == 0 && argc >= 3) {
        rc = mode_owner(c, argv[2]);
    } else if (strcmp(mode, "notify") == 0) {
        rc = mode_notify(c);
    } else {
        fprintf(stderr, "bad mode\n");
        rc = 2;
    }
    dbus_connection_flush(c);
    dbus_connection_close(c);
    dbus_connection_unref(c);
    return rc;
}
