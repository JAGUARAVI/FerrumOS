/*
 * Stubs for the two libsystemd entry points referenced by libdbus-1.a.
 *
 * The probe is a client: it never uses systemd socket activation, so these
 * paths are unreachable.  The stubs let the test link the real static
 * libdbus-1.a (Ubuntu dbus 1.14.10) without staging libsystemd for the
 * faster non-core checks.  The core two-process proof uses the real
 * libdbus-1.so.3 dynamic library.
 */
int sd_is_socket(int fd, int family, int type, int listening) {
    (void)fd;
    (void)family;
    (void)type;
    (void)listening;
    return 0;
}

int sd_listen_fds(int unset_environment) {
    (void)unset_environment;
    return 0;
}
