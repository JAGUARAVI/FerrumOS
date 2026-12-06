/*
 * gnome-launch: prepare the FerrumOS guest for a real GNOME/Hyprland
 * session and exec the requested Linux-ABI program with the staged runtime
 * environment.
 *
 * The guest root is the read-only initrd; the staged Linux runtime lives on
 * the FerrumFS2 data partition mounted at /disk.  The display stack (GLib,
 * GSettings, GI typelibs, GIO modules, gdk-pixbuf, GTK, XKB, fonts and the
 * GNOME Shell data files) is installed under /disk/usr, so this launcher
 * publishes `/usr -> /disk/usr` as a symlink.  That keeps the absolute
 * paths compiled into GLib/GNOME working without patching every library.
 *
 * This is a normal Linux-ABI program: the kernel runs it with the staged
 * loader, and it execve()s the requested program after setting the
 * environment.  It prints GNOME-LAUNCH-* markers to the serial console.
 *
 * `--gnome-session` is the packaged-session entry point.  It supervises the
 * pieces a nested GNOME Shell needs on FerrumOS: the session D-Bus broker is
 * started by the session manager (user/programs/session.rs) and this process
 * starts the outer Xwayland, the minimal X11 redirect WM, the EGL probe and
 * then GNOME Shell itself.  It waits for the shell, kills the two helpers and
 * returns the shell status, so `ferrum-session` sees a normal client exit.
 *
 * Build (the gates do this):
 *   gcc -O2 -static -no-pie tests/desktop/gnome_launch.c -o build/diskbin/gnome-launch
 */
#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <dirent.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <sys/ioctl.h>
#include <time.h>
#include <unistd.h>

/* Linux virtgpu UAPI subset: the 2D virtio-gpu model still creates a render
 * node but reports 3D_FEATURES=0.  Renderer selection must require the 3D
 * feature, not just a node path. */
struct virtgpu_getparam {
  unsigned long long param;
  unsigned long long value;
};
#define VIRTGPU_PARAM_3D_FEATURES 1ULL
#define DRM_IOCTL_VIRTGPU_GETPARAM \
  _IOWR('d', 0x43, struct virtgpu_getparam)

/* Set by configure_renderer(): 1 when the session selected the virtio-gpu
 * render node (Xwayland must then bring up glamor/DRI3 instead of -shm). */
static int g_render_node;

/* Set by the optional SIGTERM handler.  A graphical login manager stops the
 * session by asking the packaged session supervisor to exit; without a
 * gnome-session daemon (see THIRD-PARTY-NOTICES) that request arrives as
 * SIGTERM on this supervisor rather than through GNOME's own logout UI. */
static volatile sig_atomic_t g_stop;

static void request_stop(int sig) {
  (void)sig;
  g_stop = 1;
}

/* Xwayland and Mutter each own a DRM open description, so the kernel creates
 * one virgl context per client (client slot + 1).  Do not force Xwayland onto
 * softpipe: its glamor/DRI3 buffers must be real virgl resources shared with
 * the client, and the native compositor reads them back through
 * FERRUM_DMABUF_SYNC. */

static void mkdir_p(const char *path, mode_t mode) {
  char buf[512];
  size_t n = strlen(path);
  if (n == 0 || n >= sizeof(buf)) return;
  memcpy(buf, path, n + 1);
  for (size_t i = 1; i < n; i++) {
    if (buf[i] == '/') {
      buf[i] = '\0';
      if (mkdir(buf, mode) != 0 && errno != EEXIST) { /* best effort */ }
      buf[i] = '/';
    }
  }
  if (mkdir(buf, mode) != 0 && errno != EEXIST) { /* best effort */ }
}

static void set_env(const char *key, const char *value) {
  if (setenv(key, value, 1) != 0) {
    fprintf(stderr, "gnome-launch: setenv %s failed: %s\n", key, strerror(errno));
  }
}

/* Keep an environment value supplied by the session manager (dm sets HOME,
 * USER, XDG_RUNTIME_DIR and the session bus address before switching to the
 * account uid).  Only fill in a default when the caller did not provide it. */
static void set_default_env(const char *key, const char *value) {
  const char *cur = getenv(key);
  if (cur && *cur) return;
  set_env(key, value);
}

/* The packaged session is also started through ferrum-session, whose generic
 * pre-session environment uses /tmp/xdg, /tmp/home and the C locale.  Those
 * are valid for the native shell but not for GNOME: mutter needs a real
 * XDG_RUNTIME_DIR for its inner Wayland socket, and GNOME Shell expects a
 * writable home and UTF-8.  Keep a DM-supplied per-user value, but replace
 * only the generic fallback. */
static void set_generic_fallback(const char *key, const char *generic,
                                 const char *value) {
  const char *cur = getenv(key);
  if (cur && *cur && strcmp(cur, generic) != 0) return;
  set_env(key, value);
}

/* The packaged FerrumOS GNOME test extension.  It is a normal GNOME Shell
 * extension installed at /disk/usr/share/gnome-shell/extensions; the session
 * settings below enable it.  It exports org.ferrum.GnomeTest (the shell's own
 * window/overview/notification state) and turns on the shell's development
 * "unsafe mode", which is what lets org.gnome.Shell.Eval answer the gate. */
static const char extension_dir[] =
    "/disk/usr/share/gnome-shell/extensions/"
    "ferrum-gnome-test.ferrum.invalid";

/* GNOME's default idle delay is 300 s.  A TCG shell can take that long to
 * reach its first frame, at which point the screensaver/lock shield paints the
 * solid screensaver primary colour (#023c88) over the desktop.  The package
 * gate is proving the desktop background, not the lock shield; keep the
 * session unlocked and non-idling through a keyfile GSettings backend. */
static void write_session_settings(void) {
  mkdir_p("/tmp/config/glib-2.0/settings", 0755);
  const char *path = "/tmp/config/glib-2.0/settings/keyfile";
  int fd = open(path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
  if (fd < 0) {
    fprintf(stderr, "gnome-launch: settings keyfile %s: %s\n", path,
            strerror(errno));
    return;
  }
  /* The workspace count is pinned to four so the gate can move a window to a
   * second workspace and switch back deterministically (dynamic workspaces
   * remove empty ones).  Super+A is the packaged app-grid shortcut; it is the
   * schema default but stated here so a future schema change is caught.
   * Screen locking stays off (the gate has no PAM-backed unlock dialog); the
   * session lock test uses org.gnome.ScreenSaver, which works without the
   * idle lock. */
  static const char text[] =
      "[org/gnome/desktop/screensaver]\n"
      "lock-enabled=false\n"
      "idle-activation-enabled=false\n"
      "\n"
      "[org/gnome/desktop/session]\n"
      "idle-delay=uint32 0\n"
      "\n"
      "[org/gnome/mutter]\n"
      "dynamic-workspaces=false\n"
      "\n"
      "[org/gnome/desktop/wm/preferences]\n"
      "num-workspaces=4\n"
      "\n"
      "[org/gnome/shell/keybindings]\n"
      "toggle-application-view=['<Super>a']\n"
      "\n"
      "[org/gnome/shell]\n"
      "enabled-extensions=['ferrum-gnome-test.ferrum.invalid']\n"
      "disable-user-extensions=false\n";
  size_t off = 0;
  while (off < sizeof(text) - 1) {
    ssize_t n = write(fd, text + off, sizeof(text) - 1 - off);
    if (n <= 0) break;
    off += (size_t)n;
  }
  close(fd);
  printf("GNOME-LAUNCH-SETTINGS keyfile=%s bytes=%zu extension=%s\n", path,
         off, access(extension_dir, R_OK) == 0 ? "present" : "absent");
}

static void publish_backgrounds(void) {
  const char *link = "/usr/share/backgrounds";
  const char *target = "/disk/usr/share/backgrounds";
  static const char *names[] = {"adwaita-l.jpg", "adwaita-d.jpg"};
  struct stat st;
  if (lstat(link, &st) != 0) {
    if (symlink(target, link) == 0) {
      printf("GNOME-LAUNCH-ROOT backgrounds=link\n");
    } else {
      fprintf(stderr, "gnome-launch: symlink %s failed: %s\n", link,
              strerror(errno));
    }
    return;
  }
  if (!S_ISDIR(st.st_mode)) {
    /* Already a symlink (idempotent launch) or an unexpected object. */
    printf("GNOME-LAUNCH-ROOT backgrounds=present\n");
    return;
  }
  mkdir_p("/usr/share/backgrounds/gnome", 0755);
  int made = 0;
  for (size_t i = 0; i < sizeof(names) / sizeof(names[0]); i++) {
    char dst[256], src[256];
    snprintf(dst, sizeof(dst), "/usr/share/backgrounds/gnome/%s", names[i]);
    snprintf(src, sizeof(src), "/disk/usr/share/backgrounds/gnome/%s", names[i]);
    if (lstat(dst, &st) != 0 && symlink(src, dst) == 0) made++;
  }
  printf("GNOME-LAUNCH-ROOT backgrounds=files-%d\n", made);
}

static void publish_usr(void) {
  /* The initrd already owns /usr/share/dbus-1 (the native D-Bus service
   * files), so /usr cannot be replaced wholesale.  Publish each staged
   * directory instead.  All of these live on the FFS2 data partition at
   * /disk/usr; the compiled absolute paths in GLib and GNOME Shell then
   * resolve unchanged. */
  static const struct { const char *link; const char *target; } links[] = {
    {"/usr/lib", "/disk/usr/lib"},
    {"/usr/bin", "/disk/usr/bin"},
    {"/usr/libexec", "/disk/usr/libexec"},
    {"/usr/share/gnome-shell", "/disk/usr/share/gnome-shell"},
    {"/usr/share/glib-2.0", "/disk/usr/share/glib-2.0"},
    {"/usr/share/icons", "/disk/usr/share/icons"},
    {"/usr/share/X11", "/disk/usr/share/X11"},
    {"/usr/share/mime", "/disk/usr/share/mime"},
    {"/usr/share/fonts", "/disk/usr/share/fonts"},
    {"/usr/share/xml", "/disk/usr/share/xml"},
    {"/usr/share/fontconfig", "/disk/usr/share/fontconfig"},
    {"/usr/share/locale", "/disk/usr/share/locale"},
    {"/usr/share/dbus-1/interfaces", "/disk/usr/share/dbus-1/interfaces"},
    {"/usr/share/wayland-sessions", "/disk/usr/share/wayland-sessions"},
    {"/usr/share/xsessions", "/disk/usr/share/xsessions"},
  };
  int made = 0;
  for (size_t i = 0; i < sizeof(links) / sizeof(links[0]); i++) {
    struct stat st;
    if (lstat(links[i].link, &st) == 0) continue;
    if (symlink(links[i].target, links[i].link) != 0 && errno != EEXIST) {
      fprintf(stderr, "gnome-launch: symlink %s failed: %s\n", links[i].link,
              strerror(errno));
    } else {
      made++;
    }
  }
  publish_backgrounds();
  if (made) printf("GNOME-LAUNCH-ROOT usr-links=%d\n", made);
}

/* Copy the staged Linux shell to the writable memfs.  The GNOME image
 * patches Xwayland's Popen() and glibc's popen()/system() `/bin/sh` literal
 * to /tmp/sh: the initrd's /bin/sh is the FerrumOS native shell, which a
 * Linux child cannot exec.  /tmp is per-boot, so this is idempotent. */
static int copy_executable(const char *src, const char *dst) {
  int in = open(src, O_RDONLY);
  if (in < 0) return -1;
  int out = open(dst, O_WRONLY | O_CREAT | O_TRUNC, 0755);
  if (out < 0) { close(in); return -1; }
  char buf[65536];
  ssize_t n;
  int rc = 0;
  while ((n = read(in, buf, sizeof(buf))) > 0) {
    ssize_t off = 0;
    while (off < n) {
      ssize_t w = write(out, buf + off, (size_t)(n - off));
      if (w <= 0) { rc = -1; break; }
      off += w;
    }
    if (rc != 0) break;
  }
  if (n < 0) rc = -1;
  close(in);
  close(out);
  if (rc == 0) chmod(dst, 0755);
  return rc;
}

static void stage_tmp_sh(void) {
  struct stat st;
  mkdir_p("/tmp/bin", 0755);
  mkdir_p("/tmp/.X11-unix", 01777);
  chmod("/tmp/.X11-unix", 01777);
  if (stat("/tmp/bin/xkbcomp", &st) != 0 &&
      copy_executable("/disk/bin/xkbcomp", "/tmp/bin/xkbcomp") != 0) {
    fprintf(stderr, "gnome-launch: /tmp/bin/xkbcomp copy failed: %s\n",
            strerror(errno));
  }
  if (stat("/tmp/sh", &st) == 0) return;
  if (copy_executable("/disk/bin/sh", "/tmp/sh") == 0) {
    printf("GNOME-LAUNCH-TMP-SH src=/disk/bin/sh dst=/tmp/sh "
           "xkbcomp=/tmp/bin/xkbcomp\n");
  } else {
    fprintf(stderr, "gnome-launch: /tmp/sh copy failed: %s\n",
            strerror(errno));
  }
}


/* -------------------------------------------------------------------------
 * Nested GNOME session supervisor (--gnome-session)
 *
 * This mirrors the exact sequence the live 2026-11-28 evidence used:
 * session bus -> outer Xwayland -> X11 redirect WM -> EGL probe -> shell.
 * The WM's stdout goes to a file (it logs every map/focus and would block on
 * a full pipe); the supervisor polls that file for X11-WM-READY, so nothing
 * is inferred from a fixed sleep.
 * ---------------------------------------------------------------------- */

static int read_text_file(const char *path, char *buf, size_t size) {
  int fd = open(path, O_RDONLY);
  if (fd < 0) return -1;
  ssize_t n = read(fd, buf, size - 1);
  close(fd);
  if (n < 0) return -1;
  buf[n] = 0;
  return (int)n;
}

/* A shell that starts but never creates its X11 stage window is hard to
 * attribute from the console.  This helper samples the live Linux-ABI shell
 * process through /proc and the X11 WM log while the supervisor waits. */
static void dump_shell_state(pid_t pid, const char *label) {
  char path[64], buf[4096], wchan[128] = "?", state[32] = "?";
  char syscall[512] = "?";
  snprintf(path, sizeof(path), "/proc/%d/wchan", (int)pid);
  if (read_text_file(path, wchan, sizeof(wchan)) < 0) strcpy(wchan, "-");
  snprintf(path, sizeof(path), "/proc/%d/status", (int)pid);
  if (read_text_file(path, buf, sizeof(buf)) > 0) {
    char *p = strstr(buf, "State:");
    if (p) {
      char *nl = strchr(p, '\n');
      size_t n = nl ? (size_t)(nl - p) : strlen(p);
      if (n >= sizeof(state)) n = sizeof(state) - 1;
      memcpy(state, p, n);
      state[n] = 0;
    }
  }
  snprintf(path, sizeof(path), "/proc/%d/syscall", (int)pid);
  if (read_text_file(path, syscall, sizeof(syscall)) < 0) strcpy(syscall, "-");
  char *nl = strchr(syscall, '\n');
  if (nl) *nl = 0;
  printf("GNOME-SHELL-STATE %s pid=%d %s wchan=%s syscall=%s\n",
         label, (int)pid, state, wchan, syscall);
  fflush(stdout);
  if (read_text_file("/tmp/gnome-x11wm.log", buf, sizeof(buf)) > 0) {
    size_t n = strlen(buf);
    const char *tail = buf + (n > 2000 ? n - 2000 : 0);
    printf("GNOME-SHELL-WMLOG %s\n%s\n", label, tail);
    fflush(stdout);
  }
}

static void shell_diag_loop(pid_t pid) {
  static const int delays[] = {60, 300, 900};
  int last = 0;
  for (size_t i = 0; i < sizeof(delays) / sizeof(delays[0]); i++) {
    sleep((unsigned)(delays[i] - last));
    last = delays[i];
    char label[16];
    snprintf(label, sizeof(label), "t%ds", delays[i]);
    dump_shell_state(pid, label);
  }
  _exit(0);
}

static pid_t spawn_child(char *const argv[], const char *stdout_path) {
  pid_t pid = fork();
  if (pid < 0) {
    fprintf(stderr, "gnome-launch: fork %s: %s\n", argv[0], strerror(errno));
    return -1;
  }
  if (pid == 0) {
    if (stdout_path) {
      int fd = open(stdout_path, O_WRONLY | O_CREAT | O_TRUNC, 0644);
      if (fd >= 0) {
        dup2(fd, STDOUT_FILENO);
        close(fd);
      }
    }
    execv(argv[0], argv);
    fprintf(stderr, "gnome-launch: exec %s failed: %s\n", argv[0],
            strerror(errno));
    _exit(127);
  }
  return pid;
}

static int wait_marker_in_file(const char *path, const char *marker,
                               int timeout_s) {
  time_t end = time(NULL) + timeout_s;
  size_t off = 0;
  char buf[4096];
  while (time(NULL) < end) {
    int fd = open(path, O_RDONLY);
    if (fd >= 0) {
      if (lseek(fd, (off_t)off, SEEK_SET) == (off_t)off) {
        ssize_t n = read(fd, buf, sizeof(buf));
        if (n > 0) {
          off += (size_t)n;
          if (memmem(buf, (size_t)n, marker, strlen(marker)) != NULL) {
            close(fd);
            return 0;
          }
        }
      }
      close(fd);
    }
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 200 * 1000 * 1000 };
    nanosleep(&ts, NULL);
  }
  return -1;
}

static int connect_path(const char *path) {
  int fd = socket(AF_UNIX, SOCK_STREAM, 0);
  if (fd < 0) return -1;
  struct sockaddr_un sa;
  memset(&sa, 0, sizeof(sa));
  sa.sun_family = AF_UNIX;
  if (strlen(path) >= sizeof(sa.sun_path)) {
    close(fd);
    return -1;
  }
  strcpy(sa.sun_path, path);
  int rc = connect(fd, (struct sockaddr *)&sa, sizeof(sa));
  close(fd);
  return rc;
}

static int wait_bus(const char *address, int timeout_s) {
  const char *p = strstr(address, "unix:path=");
  if (!p) return -1;
  p += strlen("unix:path=");
  char path[256];
  size_t n = strcspn(p, ",;");
  if (n == 0 || n >= sizeof(path)) return -1;
  memcpy(path, p, n);
  path[n] = 0;
  time_t end = time(NULL) + timeout_s;
  while (time(NULL) < end) {
    if (connect_path(path) == 0) {
      printf("GNOME-SESSION-BUS path=%s\n", path);
      return 0;
    }
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 200 * 1000 * 1000 };
    nanosleep(&ts, NULL);
  }
  fprintf(stderr, "gnome-launch: session bus %s did not appear\n", path);
  return -1;
}

static void stop_child(pid_t pid) {
  if (pid <= 0) return;
  kill(pid, SIGTERM);
  for (int i = 0; i < 40; i++) {
    int st = 0;
    pid_t r = waitpid(pid, &st, WNOHANG);
    if (r == pid || (r < 0 && errno == ECHILD)) return;
    struct timespec ts = { .tv_sec = 0, .tv_nsec = 50 * 1000 * 1000 };
    nanosleep(&ts, NULL);
  }
  kill(pid, SIGKILL);
  waitpid(pid, NULL, 0);
}

static int run_nested_session(const char *display) {
  const char *addr = getenv("DBUS_SESSION_BUS_ADDRESS");
  if (!addr || !*addr) {
    fprintf(stderr, "gnome-launch: no DBUS_SESSION_BUS_ADDRESS; the session "
                    "manager must start the native broker\n");
    return 1;
  }
  if (wait_bus(addr, 120) != 0) return 1;

  const char *wm_log = "/tmp/gnome-x11wm.log";
  unlink(wm_log);

  char *xwayland_argv[20];
  int xn = 0;
  xwayland_argv[xn++] = "/disk/bin/Xwayland";
  xwayland_argv[xn++] = (char *)display;
  if (!g_render_node) {
    /* `-shm` makes Xwayland skip glamor entirely; only request it on the
     * softpipe fallback.  A GPU session lets Xwayland bring up GBM/DRI3 on
     * the virtio render node; the native compositor imports its prime
     * buffers and composites them with the CPU blit. */
    xwayland_argv[xn++] = "-shm";
  }
  xwayland_argv[xn++] = "-rootless";
  xwayland_argv[xn++] = "-xkbdir";
  xwayland_argv[xn++] = "/disk/share/xkb";
  xwayland_argv[xn++] = "-nolock";
  xwayland_argv[xn++] = "-fp";
  xwayland_argv[xn++] = "built-ins";
  xwayland_argv[xn++] = "-noreset";
  xwayland_argv[xn++] = "-nolisten";
  xwayland_argv[xn++] = "tcp";
  xwayland_argv[xn] = NULL;
  pid_t xw = spawn_child(xwayland_argv, NULL);
  if (xw < 0) return 1;
  printf("GNOME-SESSION-XWAYLAND pid=%d display=%s\n", (int)xw, display);
  fflush(stdout);

  char *wm_argv[] = { "/disk/bin/gnome-x11wm", (char *)display, NULL };
  pid_t wm = spawn_child(wm_argv, wm_log);
  if (wm < 0) { stop_child(xw); return 1; }
  printf("GNOME-SESSION-WM pid=%d log=%s\n", (int)wm, wm_log);
  fflush(stdout);
  /* Xwayland's XKB/GLX bring-up is CPU-bound; the WM retries XOpenDisplay
   * for an hour.  Ten minutes is the observed TCG envelope; KVM is seconds. */
  if (wait_marker_in_file(wm_log, "X11-WM-READY", 900) != 0) {
    fprintf(stderr, "gnome-launch: X11 WM never reached X11-WM-READY\n");
    stop_child(wm);
    stop_child(xw);
    return 1;
  }
  printf("GNOME-SESSION-WM-READY display=%s\n", display);
  fflush(stdout);

  char *egl_argv[] = { "/disk/bin/gnome-eglprobe", NULL };
  if (g_render_node) setenv("FERRUM_EGLPROBE_RENDER", "1", 1);
  pid_t egl = spawn_child(egl_argv, NULL);
  if (egl < 0) { stop_child(wm); stop_child(xw); return 1; }
  int est = 0;
  pid_t er;
  do {
    er = waitpid(egl, &est, 0);
  } while (er < 0 && errno == EINTR);
  if (er != egl || !WIFEXITED(est) || WEXITSTATUS(est) != 0) {
    fprintf(stderr, "gnome-launch: EGL probe failed status=%d errno=%d\n", est,
            er < 0 ? errno : 0);
    stop_child(wm);
    stop_child(xw);
    return 1;
  }
  printf("GNOME-SESSION-EGLPROBE-OK\n");
  fflush(stdout);

  char *shell_argv[10];
  int sn = 0;
  shell_argv[sn++] = "/disk/bin/gnome-shell";
  shell_argv[sn++] = (char *)"--nested";
  shell_argv[sn++] = (char *)"--wayland";
  shell_argv[sn++] = (char *)"--no-x11";
  shell_argv[sn++] = (char *)"--wayland-display=wayland-gnome";
  shell_argv[sn] = NULL;
  pid_t shell = spawn_child(shell_argv, NULL);
  if (shell < 0) { stop_child(wm); stop_child(xw); return 1; }
  printf("GNOME-SESSION-SHELL pid=%d\n", (int)shell);
  fflush(stdout);
  struct sigaction stop_sa;
  memset(&stop_sa, 0, sizeof(stop_sa));
  stop_sa.sa_handler = request_stop;
  sigemptyset(&stop_sa.sa_mask);
  sigaction(SIGTERM, &stop_sa, NULL);
  sigaction(SIGINT, &stop_sa, NULL);
  pid_t diag = fork();
  if (diag == 0) {
    shell_diag_loop(shell);
  }
  int st = 0;
  int code = 1;
  for (;;) {
    pid_t r = waitpid(shell, &st, WNOHANG);
    if (r == shell) {
      code = WIFEXITED(st) ? WEXITSTATUS(st) : 128 + WTERMSIG(st);
      break;
    }
    if (r < 0 && errno != EINTR) {
      code = 1;
      break;
    }
    if (g_stop) {
      /* Managed stop: reap the shell here so its Xwayland/WM helpers do not
       * outlive the session.  The supervisor reports success to ferrum-session
       * and dm, which then releases the logind session and returns to the
       * greeter. */
      printf("GNOME-SESSION-STOP reason=signal request=supervisor\n");
      fflush(stdout);
      kill(shell, SIGTERM);
      int reaped = 0;
      for (int i = 0; i < 200; i++) {
        r = waitpid(shell, &st, WNOHANG);
        if (r == shell || (r < 0 && errno == ECHILD)) {
          reaped = 1;
          break;
        }
        struct timespec wait_ts = {.tv_sec = 0, .tv_nsec = 50 * 1000 * 1000};
        nanosleep(&wait_ts, NULL);
      }
      if (!reaped) {
        kill(shell, SIGKILL);
        waitpid(shell, &st, 0);
      }
      code = 0;
      break;
    }
    struct timespec poll_ts = {.tv_sec = 0, .tv_nsec = 200 * 1000 * 1000};
    nanosleep(&poll_ts, NULL);
  }
  if (diag > 0) kill(diag, SIGKILL);
  stop_child(wm);
  stop_child(xw);
  printf("GNOME-SESSION-DONE status=%d\n", code);
  fflush(stdout);
  return code;
}

/* Pick the renderer from facts, not a fixed software default.  A
 * virtio-gpu-gl guest has /dev/dri/renderD128 and the staged Mesa
 * virtio_gpu_dri.so; Mutter's nested EGL Xlib renderer then runs through
 * Mesa's virgl driver.  When either is absent the session stays on the
 * documented 2D + softpipe path.  The marker is printed before exec so the
 * gate can distinguish a GPU session from a fallback without inferring it
 * from a later renderer string. */
static int open_render_node(char *out, size_t size) {
  static const char *candidates[] = {
    "/dev/dri/renderD128", "/dev/dri/renderD129", "/dev/dri/renderD130",
  };
  for (size_t i = 0; i < sizeof(candidates) / sizeof(candidates[0]); i++) {
    int fd = open(candidates[i], O_RDWR | O_CLOEXEC);
    if (fd < 0) continue;
    close(fd);
    snprintf(out, size, "%s", candidates[i]);
    return 1;
  }
  return 0;
}

static int render_node_has_3d(const char *node) {
  int fd = open(node, O_RDWR | O_CLOEXEC);
  if (fd < 0) return 0;
  struct virtgpu_getparam p;
  unsigned long long value = 0;
  memset(&p, 0, sizeof(p));
  p.param = VIRTGPU_PARAM_3D_FEATURES;
  /* Linux's UAPI: `value` is a user pointer to the output, not the output
   * itself.  Passing 0 makes the kernel return EFAULT and every real GL
   * device would look like a 2D fallback. */
  p.value = (unsigned long long)(uintptr_t)&value;
  int ok = ioctl(fd, DRM_IOCTL_VIRTGPU_GETPARAM, &p) == 0 && value != 0;
  close(fd);
  return ok;
}

static void configure_renderer(void) {
  const char *forced = getenv("FERRUM_GNOME_GPU");
  int force_soft = forced && (strcmp(forced, "softpipe") == 0 ||
                              strcmp(forced, "0") == 0);
  char node[64];
  int have_node = !force_soft && open_render_node(node, sizeof(node));
  int have_driver = access("/disk/lib/dri/virtio_gpu_dri.so", R_OK) == 0;
  int have_3d = have_node && render_node_has_3d(node);
  if (have_node && have_driver && have_3d) {
    g_render_node = 1;
    unsetenv("LIBGL_ALWAYS_SOFTWARE");
    unsetenv("GALLIUM_DRIVER");
    unsetenv("MESA_LOADER_DRIVER_OVERRIDE");
    /* Cogl logs GL_VENDOR/GL_RENDERER under COGL_DEBUG=winsys.  The shell's
     * stderr is the serial console, so the gate can require the real
     * renderer of Mutter's own context instead of trusting a probe. */
    set_env("COGL_DEBUG", "winsys");
    printf("GNOME-LAUNCH-GPU mode=virtio-gpu renderer=virgl render_node=%s "
           "driver=/disk/lib/dri/virtio_gpu_dri.so\n", node);
  } else {
    const char *why = force_soft ? "forced-softpipe" :
                      !have_node ? "no-render-node" :
                      !have_driver ? "no-virtio-driver" :
                      "no-3d-features";
    set_env("GALLIUM_DRIVER", "softpipe");
    set_env("LIBGL_ALWAYS_SOFTWARE", "1");
    set_env("MESA_LOADER_DRIVER_OVERRIDE", "swrast");
    printf("GNOME-LAUNCH-GPU mode=softpipe reason=%s\n", why);
  }
  fflush(stdout);
  /* Mesa's compiled-in DRI search path is the host /usr/lib/.../dri, which
   * does not exist in the guest; the staged drivers live in /disk/lib/dri.
   * Keep this independent of the driver choice so a fallback still loads. */
  set_env("LIBGL_DRIVERS_PATH", "/disk/lib/dri");
  set_env("GBM_BACKENDS_PATH", "/disk/lib/gbm");
  set_env("__EGL_VENDOR_LIBRARY_FILENAMES",
          "/disk/share/glvnd/egl_vendor.d/50_mesa.json");
}

int main(int argc, char **argv) {
  const char *display = NULL;
  const char *wayland_display = "/run/wayland-0";
  int wayland_debug = 0;
  int argi = 1;
  while (argi < argc && strncmp(argv[argi], "--", 2) == 0) {
    if (strcmp(argv[argi], "--display") == 0 && argi + 1 < argc) {
      display = argv[argi + 1];
      argi += 2;
    } else if (strncmp(argv[argi], "--display=", 10) == 0) {
      display = argv[argi] + 10;
      argi++;
    } else if (strcmp(argv[argi], "--wayland-display") == 0 && argi + 1 < argc) {
      wayland_display = argv[argi + 1];
      argi += 2;
    } else if (strncmp(argv[argi], "--wayland-display=", 18) == 0) {
      wayland_display = argv[argi] + 18;
      argi++;
    } else if (strcmp(argv[argi], "--wayland-debug") == 0) {
      wayland_debug = 1;
      argi++;
    } else {
      break;
    }
  }
  int gnome_session = 0;
  if (argi < argc && strcmp(argv[argi], "--gnome-session") == 0) {
    gnome_session = 1;
    argi++;
  }
  if (!gnome_session && argi >= argc) {
    fprintf(stderr, "usage: gnome-launch [--display D] [--wayland-display P] "
                    "PROGRAM [ARG...]\n"
                    "       gnome-launch --gnome-session [--display D]\n");
    return 2;
  }
  if (gnome_session) {
    if (!display) display = ":9";
  }

  publish_usr();
  mkdir_p("/run/gnome", 0700);
  mkdir_p("/disk/home/ferrum", 0755);
  mkdir_p("/tmp/home", 0755);
  mkdir_p("/tmp/xdg", 0700);
  mkdir_p("/tmp/cache", 0755);
  mkdir_p("/tmp/config", 0755);
  mkdir_p("/tmp/share", 0755);
  mkdir_p("/tmp/xkbc", 0777);
  write_session_settings();
  stage_tmp_sh();

  /* The staged runtime is flat under /disk/lib; the glibc loader and every
   * GNOME library live there.  /usr is published above for the absolute
   * paths compiled into GLib and GNOME Shell. */
  set_env("LD_LIBRARY_PATH",
          "/disk/lib:/disk/lib64:/disk/usr/lib/x86_64-linux-gnu:"
          "/usr/lib/gnome-shell:/usr/lib/x86_64-linux-gnu/mutter-14");
  /* Helpers spawned by Xwayland/mutter (xkbcomp, libexec helpers) must be
   * found by name; /usr/bin resolves through the staged-root links. */
  set_env("PATH", "/disk/bin:/bin:/usr/bin");
  configure_renderer();
  set_generic_fallback("XDG_RUNTIME_DIR", "/tmp/xdg", "/run/gnome");
  set_default_env("WAYLAND_DISPLAY", wayland_display);
  if (display) set_env("DISPLAY", display);
  set_default_env("XDG_SESSION_TYPE", "wayland");
  set_default_env("XDG_CURRENT_DESKTOP", "GNOME");
  set_default_env("XDG_SESSION_DESKTOP", "gnome");
  set_default_env("DESKTOP_SESSION", "gnome");
  /* A display-manager login supplies the account's passwd home.  The test
   * image has no user-owned home directory (the writable FFS2 seed owns
   * /home/ferrum as root), so an unprivileged session would otherwise run
   * with an unwritable HOME.  Keep a writable account home; only fall back to
   * the session scratch directory when it is not writable. */
  {
    const char *cur_home = getenv("HOME");
    if (!cur_home || !*cur_home || access(cur_home, W_OK) != 0) {
      printf("GNOME-LAUNCH-HOME src=%s fallback=/tmp/home uid=%d\n",
             (cur_home && *cur_home) ? cur_home : "(unset)", (int)getuid());
      set_env("HOME", "/tmp/home");
    }
  }
  set_generic_fallback("HOME", "/tmp/home", "/disk/home/ferrum");
  set_default_env("USER", "ferrum");
  set_default_env("LOGNAME", "ferrum");
  set_default_env("SHELL", "/bin/sh");
  set_env("XDG_DATA_DIRS", "/disk/usr/share:/disk/share:/disk/fonts");
  set_env("XDG_CONFIG_DIRS", "/disk/etc/xdg");
  set_env("GSETTINGS_SCHEMA_DIR", "/disk/usr/share/glib-2.0/schemas");
  /* Use a keyfile backend, not dconf: the session bus is present but dconf
   * service activation is not part of this milestone.  The keyfile carries
   * the no-idle/no-lock overrides above and leaves every other key at its
   * compiled schema default. */
  set_env("XDG_CONFIG_HOME", "/tmp/config");
  set_env("GSETTINGS_BACKEND", "keyfile");
  set_env("GI_TYPELIB_PATH",
          "/disk/usr/lib/x86_64-linux-gnu/gjs/girepository-1.0:"
          "/disk/usr/lib/x86_64-linux-gnu/girepository-1.0:"
          "/disk/usr/lib/x86_64-linux-gnu/mutter-14:"
          "/disk/usr/lib/gnome-shell");
  set_env("GIO_MODULE_DIR", "/disk/usr/lib/x86_64-linux-gnu/gio/modules");
  set_env("GDK_PIXBUF_MODULE_FILE",
          "/disk/usr/lib/x86_64-linux-gnu/gdk-pixbuf-2.0/2.10.0/loaders.cache");
  set_env("GTK_IM_MODULE_FILE",
          "/disk/usr/lib/x86_64-linux-gnu/gtk-3.0/3.0.0/immodules.cache");
  set_env("XKB_CONFIG_ROOT", "/disk/share/xkb");
  set_env("XKB_CONFIG_EXTRA_PATH", "/disk/share/xkb");
  set_env("FONTCONFIG_FILE", "/disk/etc/fonts/fonts.conf");
  set_env("FONTCONFIG_PATH", "/disk/etc/fonts");
  set_generic_fallback("LANG", "C", "C.UTF-8");
  set_generic_fallback("LC_ALL", "C", "C.UTF-8");
  /* The session manager starts the native broker inside the per-login
   * runtime directory and exports DBUS_SESSION_BUS_ADDRESS to the session
   * leader; a helper launched by the gate (`gnome-launch /bin/gdbus ...`)
   * inherits it.  When it is absent, find the broker the session launcher
   * runs.  `ferrum-session` names the relayed socket `bus` under
   * /tmp/ferrum-dm-session/run-<slot>; the older `session_bus_socket` name is
   * kept as a fallback so an image with a previous launcher still resolves.
   * The standard /run/dbus path is last: it is root-owned and only exists
   * when a display manager published a system-wide session broker. */
  {
    const char *bus = getenv("DBUS_SESSION_BUS_ADDRESS");
    if (!bus || !*bus) {
      static const char *leaf_names[] = { "bus", "session_bus_socket" };
      static const char *standard[] = {
        "/run/dbus/session_bus_socket",
        "/run/dbus/bus",
      };
      char path[256] = "";
      for (size_t s = 0; s < sizeof(standard) / sizeof(standard[0]); s++) {
        if (access(standard[s], F_OK) == 0) {
          snprintf(path, sizeof(path), "%s", standard[s]);
          break;
        }
      }
      if (!path[0]) {
        DIR *d = opendir("/tmp/ferrum-dm-session");
        if (d) {
          struct dirent *e;
          while (!path[0] && (e = readdir(d)) != NULL) {
            if (strncmp(e->d_name, "run-", 4) != 0) continue;
            for (size_t l = 0;
                 l < sizeof(leaf_names) / sizeof(leaf_names[0]); l++) {
              char cand[256];
              snprintf(cand, sizeof(cand),
                       "/tmp/ferrum-dm-session/%.*s/%s",
                       (int)sizeof(cand) - 64, e->d_name, leaf_names[l]);
              if (access(cand, F_OK) == 0) {
                snprintf(path, sizeof(path), "%s", cand);
                break;
              }
            }
          }
          closedir(d);
        }
      }
      if (path[0]) {
        char addr[300];
        snprintf(addr, sizeof(addr), "unix:path=%s", path);
        set_env("DBUS_SESSION_BUS_ADDRESS", addr);
        printf("GNOME-LAUNCH-SESSION-BUS path=%s\n", path);
      } else {
        set_env("DBUS_SESSION_BUS_ADDRESS",
                "unix:path=/run/dbus/session_bus_socket");
      }
    }
  }
  /* The display manager starts a real system bus with the system services
   * before the session.  Use it when it is reachable: GNOME Shell's system
   * proxies (UPower, Accounts, PolicyKit, ColorManager, NetworkManager) must
   * see those owners.  A standalone launcher without a system bus keeps the
   * old session-broker fallback so it still starts. */
  {
    const char *sys = getenv("DBUS_SYSTEM_BUS_ADDRESS");
    if (!sys || !*sys) {
      if (connect_path("/run/dbus/system_bus_socket") == 0) {
        set_env("DBUS_SYSTEM_BUS_ADDRESS",
                "unix:path=/run/dbus/system_bus_socket");
      } else {
        const char *sess = getenv("DBUS_SESSION_BUS_ADDRESS");
        set_env("DBUS_SYSTEM_BUS_ADDRESS",
                (sess && *sess) ? sess
                                : "unix:path=/run/dbus/session_bus_socket");
      }
    }
  }
  set_env("NO_AT_BRIDGE", "1");
  set_env("GSK_RENDERER", "cairo");
  /* TCG makes SpiderMonkey's baseline/Ion warm-up more expensive than the
   * interpreter; gjs documents this switch for constrained environments. */
  set_env("GJS_DISABLE_JIT", "1");
  if (wayland_debug) set_env("WAYLAND_DEBUG", "1");

  if (gnome_session) {
    /* The packaged GNOME runtime has no gnome-session and therefore no
     * org.gnome.SessionManager owner.  dm legitimately supplies
     * XDG_SESSION_ID from pam_systemd; GNOME Shell 46 then builds its
     * session-manager proxy and sleeps before owning org.gnome.Shell.
     * The logind session is already established by PAM, so hide the id from
     * this standalone shell and use its no-session-manager startup path. */
    unsetenv("XDG_SESSION_ID");
    printf("GNOME-LAUNCH session=gnome display=%s uid=%d\n", display,
           (int)getuid());
    fflush(stdout);
    fflush(stderr);
    return run_nested_session(display);
  }
  printf("GNOME-LAUNCH exec=%s pid=%d uid=%d\n", argv[argi], (int)getpid(),
         (int)getuid());
  fflush(stdout);
  fflush(stderr);
  if (g_render_node && strstr(argv[argi], "eglprobe") != NULL)
    setenv("FERRUM_EGLPROBE_RENDER", "1", 1);
  execv(argv[argi], &argv[argi]);
  fprintf(stderr, "gnome-launch: exec %s failed: %s\n", argv[argi],
          strerror(errno));
  return 127;
}
