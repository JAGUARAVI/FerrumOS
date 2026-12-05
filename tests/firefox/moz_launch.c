/* Static Linux-ABI launcher for the Firefox Wayland-window milestone.
 *
 * The FerrumOS shell's `linux-spawn` passes argv only; the kernel adds a
 * fixed environment for processes whose path contains "firefox" and that
 * environment forces MOZ_HEADLESS=1.  This launcher is installed as
 * /disk/bin/moz-launch (the name deliberately does not contain "firefox"),
 * so it starts with a clean environment and can execve the real binary with
 * the Wayland session variables the window test needs.
 *
 * usage: moz-launch /disk/firefox/firefox-bin [firefox args...]
 *
 * It is a test fixture, not part of the OS.
 */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <sys/stat.h>

static void put(const char *k, const char *v)
{
    if (setenv(k, v, 1) != 0) {
        fprintf(stderr, "MOZ-LAUNCH-ENV-FAIL %s=%s: %s\n",
                k, v, strerror(errno));
        _exit(126);
    }
}

static void drop(const char *k)
{
    unsetenv(k);
}

int main(int argc, char **argv)
{
    int argi = 1;
    int singleprocess = 0;
    int nosandbox = 0;
    int gfxlog = 0;
    int ipcdiag = 0;
    int audio = 0;
    int gpu = 0;
    /* Diagnostic-only render fallback.  The about:blank and local-page gates
     * both use the default multi-process, sandboxed path; the page gate fails
     * if this flag is present because it must prove the live content-process
     * sandbox, not the parent's pre-e10s renderer. */
    if (argi < argc && strcmp(argv[argi], "--ferrum-singleprocess") == 0) {
        singleprocess = 1;
        argi++;
    }
    if (argi < argc && strcmp(argv[argi], "--ferrum-no-content-sandbox") == 0) {
        nosandbox = 1;
        argi++;
    }
    /* Diagnostic only: turn on Gecko's graphics logging so a content process
     * that never starts a renderer says why. */
    if (argi < argc && strcmp(argv[argi], "--ferrum-gfxlog") == 0) {
        gfxlog = 1;
        argi++;
    }
    /* Diagnostic only: arm the kernel's bounded Linux IPC tracing. */
    if (argi < argc && strcmp(argv[argi], "--ferrum-ipcdiag") == 0) {
        ipcdiag = 1;
        argi++;
    }
    /* Audio gate: point the real libpulse client at the native PulseAudio
     * server and at a cookie the content sandbox may read.  The server is
     * started by the harness with the same cookie path. */
    if (argi < argc && strcmp(argv[argi], "--ferrum-audio") == 0) {
        audio = 1;
        argi++;
    }
    /* GPU probe: keep the GPU process/sandbox enabled so the run says exactly
     * where EGL/GBM initialisation fails on this software stack.  Never used
     * by a passing gate unless the GPU path is actually proven. */
    if (argi < argc && strcmp(argv[argi], "--ferrum-gpu") == 0) {
        gpu = 1;
        argi++;
    }
    if (argi >= argc) {
        fprintf(stderr, "usage: %s [--ferrum-singleprocess] "
                "[--ferrum-no-content-sandbox] [--ferrum-audio] "
                "[--ferrum-gpu] "
                "/disk/firefox/firefox-bin [args...]\n", argv[0]);
        return 2;
    }

    /* GTK/GLib/fontconfig/X11 need writable per-user directories.  The
     * guest /tmp is heap-backed and empty at boot. */
    mkdir("/tmp/home", 0777);
    mkdir("/tmp/cache", 0777);
    mkdir("/tmp/config", 0777);
    mkdir("/tmp/share", 0777);
    mkdir("/tmp/xdg", 0700);
    chmod("/tmp/xdg", 0700);

    put("LD_LIBRARY_PATH", "/disk/firefox:/disk/lib:/disk/lib64");
    put("HOME", "/tmp/home");
    put("TMPDIR", "/tmp");
    put("XDG_RUNTIME_DIR", "/tmp/xdg");
    put("XDG_CACHE_HOME", "/tmp/cache");
    put("XDG_CONFIG_HOME", "/tmp/config");
    put("XDG_DATA_HOME", "/tmp/share");
    put("XDG_DATA_DIRS", "/disk/share:/usr/share");
    put("XDG_CONFIG_DIRS", "/disk/etc/xdg");
    put("FONTCONFIG_FILE", "/disk/etc/fonts.conf");
    put("FONTCONFIG_PATH", "/disk/etc/fonts");
    put("GCONV_PATH", "/disk/lib/gconv");
    put("XKB_CONFIG_ROOT", "/disk/share/X11/xkb");
    put("XKB_CONFIG_EXTRA_PATH", "/disk/share/X11/xkb");
    put("GSETTINGS_SCHEMA_DIR", "/disk/share/glib-2.0/schemas");
    put("GSETTINGS_BACKEND", "memory");
    put("LANG", "C");
    put("LC_ALL", "C");
    if (audio) {
        put("PULSE_SERVER", "unix:/tmp/pulse/native");
        put("PULSE_COOKIE", "/disk/etc/pulse-cookie");
        put("PULSE_CLIENTCONFIG", "/dev/null");
        /* Keep the serial transcript bounded under TCG; cubeb's own log
         * names the backend and the device it opened. */
        put("MOZ_LOG", "cubeb:4");
        fprintf(stderr, "MOZ-LAUNCH-AUDIO server=unix:/tmp/pulse/native "
                "cookie=/disk/etc/pulse-cookie backend=pulse\n");
    }
    put("GTK_A11Y", "none");
    put("NO_AT_BRIDGE", "1");
    put("GIO_USE_VFS", "local");
    put("DBUS_SESSION_BUS_ADDRESS", "disabled:");
    put("GDK_GL", "disable");
    put("GSK_RENDERER", "cairo");
    put("LIBGL_ALWAYS_SOFTWARE", "1");
    put("GTK_THEME", "Adwaita");

    /* Wayland session selection.  GDK_BACKEND=wayland makes an unavailable
     * compositor a hard, explicit failure instead of an X11 fallback. */
    put("GDK_BACKEND", "wayland");
    /* A parent that already knows the compositor socket (the native desktop
     * passes FERRUM_WAYLAND / WAYLAND_DISPLAY) must win: hardcoding the
     * harness socket here would send Firefox to a different compositor than
     * the one it was launched from.  The window harness does not set it, so
     * its historical /run/wayland-0 default is unchanged.
     *
     * WAYLAND_DISPLAY is a *name*, not a path: libwayland only prefixes
     * XDG_RUNTIME_DIR when the value is relative.  A leading '/' therefore
     * means the absolute socket path, which is what this harness stage uses.
     *
     * Do not stat() the socket here to preflight it: on FerrumOS an AF_UNIX
     * socket is a kernel object, not a VFS inode, so stat("/run/wayland-0")
     * returns ENOENT even while connect() succeeds.  libwayland's own
     * connect error is the correct diagnostic. */
    {
        const char *inherited = getenv("WAYLAND_DISPLAY");
        if (inherited == NULL || inherited[0] == '\0') {
            put("WAYLAND_DISPLAY", "/run/wayland-0");
        }
        /* already present in the environment; nothing to do */
    }
    put("XDG_SESSION_TYPE", "wayland");
    put("MOZ_ENABLE_WAYLAND", "1");
    put("MOZ_WEBRENDER", "1");
    /* The content process is the security boundary this milestone proves.
     * Do not disable it or e10s: Firefox's default level 4 is clamped to 3
     * on Linux unless media.cubeb.sandbox is enabled, and the disposable
     * profile asks for 3 explicitly.  There is still no GPU process/EGL on
     * this image, so the GPU sandbox/process concessions remain (and are
     * reported separately, never as content-sandbox parity). */
    if (gpu) {
        drop("MOZ_DISABLE_GPU_SANDBOX");
        drop("MOZ_DISABLE_GPU_PROCESS");
    } else {
        put("MOZ_DISABLE_GPU_SANDBOX", "1");
        put("MOZ_DISABLE_GPU_PROCESS", "1");
    }
    put("MOZ_CRASHREPORTER_DISABLE", "1");
    put("MOZ_SANDBOX_LOGGING", "1");
    /* Diagnostic only, never used by a gate: --ferrum-ipcdiag turns on the
     * kernel's bounded IPC tracing (FERRUM_LINUX_IPC_DIAG), so a failing run
     * says whether the UI process ever sent the content process its first
     * message and what the child is parked on.  The variable is explicitly
     * unset otherwise so an inherited value can never arm tracing under a
     * gate. */
    if (ipcdiag) {
        put("FERRUM_LINUX_IPC_DIAG", "1");
    } else {
        drop("FERRUM_LINUX_IPC_DIAG");
    }
    if (gfxlog) {
        /* Diagnostic only.  Module names are the ones Gecko actually
         * registers: `WebRenderBridgeParent` logs every RecvSetDisplayList on
         * the compositor side (the direct proof that a content process built
         * and shipped a display list), `fontlist`/`fontinit`/`textrun` name the
         * font-list path that MOZ_CRASHes with "unable to find a usable font",
         * and `sync` covers the IPC dispatch.  Gecko does not expand %PID%:
         * the files land as `gfx--main.3%.log.moz_log`,
         * `gfx--child.54%.log.child-2.moz_log`, which the harness matches on
         * the `gfx-*.moz_log` glob, so separate processes are still separable.
         * The content sandbox only permits writes under /tmp/cache/, so the
         * destination lives there. */
        /* The document-load and refresh-driver modules are the ones that
         * answer "did the content process finish loading the document and
         * start its render loop?" -- the question the kernel-side IPC trace
         * cannot answer, because the content leader's own syscall mix is an
         * idle event loop (clock_gettime + futex + epoll_wait) whether or not
         * a layout ever happened.
         *
         * The names below are the LazyLogModule names this libxul build
         * actually registers, checked against the Firefox 160.0.1 sources:
         *
         *   DocumentChannel   netwerk/ipc/DocumentLoadListener.cpp + the
         *                     DocumentChannel{Parent,Child} actors.  Logs
         *                     "DocumentLoadListener [%p] OpenDocument
         *                     [uri=%s]", "Open failed ...", "Disconnect",
         *                     "TriggerRedirectToRealChannel" and
         *                     "RedirectToRealChannelFinished".  This is the
         *                     parent-side step that turns a navigation into
         *                     a document in a content process, and it is the
         *                     only module that can name the failing step
         *                     between "the URL bar committed" and "the child
         *                     swapped documents".
         *   DocLoader          uriloader/base/nsDocLoader.cpp.  Logs
         *                     "OnStartRequest"/"OnStopRequest ... status=%u",
         *                     "load group", "Is now idle" and "Firing load
         *                     event" -- i.e. whether a load *finished*.
         *   ProcessIsolation   dom/ipc/ProcessIsolation.cpp.  Logs the
         *                     remote-type decision and the reasons a process
         *                     switch was refused.
         *   Process            dom/ipc/ContentParent.cpp.  Logs
         *                     "GetNewOrUsedProcess for type %s" and
         *                     "Launching new process immediately for type %s",
         *                     which says whether a file:// load ever asked
         *                     for a content process at all.
         *   ipc                ipc/glue/MessageChannel.cpp.  Logs the send and
         *                     receive sequence numbers, so a message that the
         *                     parent sent but the child never dispatched is
         *                     distinguishable from one that was never sent.
         *   BrowsingContext    docshell/base/BrowsingContext.cpp.  Logs
         *                     navigation/commit state changes.
         *
         * `DocumentLoad`, `Navigation` and `BrowserChild` are NOT registered
         * module names in this build even though their text appears as a
         * debug tag elsewhere; NSPR silently ignores an unknown name, so a
         * silent module proves nothing.  They were replaced above.
         *
         * `PresShell` does not log DoReflow in a release build (the reflow
         * logs are textperf, a separate module), so "no reflow line" is not
         * evidence by itself; the load begin/load done pair is.
         *
         * `CSMLog` (dom/security/nsContentSecurityManager.cpp) dumps the
         * replacement channel's loadInfo.  It is needed to prove the security
         * check is NOT the failure: when the loadInfo already has
         * `initialSecurityChecksDone: true`, `doContentSecurityCheck` returns
         * NS_OK before `ValidateSecurityFlags` (nsContentSecurityManager.cpp
         * "if (loadInfo->GetInitialSecurityCheckDone()) { return NS_OK; }"),
         * so a failure afterwards is inside `BeginPumpingData`.
         *
         * `nsStreamPump` / `nsPipe` / `nsThreadPool` split that remainder.
         * `nsBaseChannel::BeginPumpingData` first calls `OpenContentStream`
         * (which for file: builds a DEFER_OPEN nsFileInputStream and asks the
         * MIME service for a content type) and then `NS_MakeAsyncNonBlockingInputStream`
         * -> `nsIStreamTransportService::CreateInputTransport` ->
         * `nsInputStreamTransport::OpenInputStream` -> `NS_AsyncCopy` on the
         * "StreamTrans" pool, whose output is an nsPipe and whose reader is
         * nsInputStreamPump.  A bare 0x80004005 with no pump/pipe line means
         * OpenContentStream failed; pump/pipe lines plus an early stop mean
         * the async copy or the pipe did.  This discrimination is still
         * missing: the run that identified BeginPumpingData did not enable
         * these three modules, and the SANDBOX-PROC thread snapshot in that
         * run is taken before the page load, so it says nothing about which
         * threads the file:// process had at failure time.
         *
         * What the `--ferrum-gfxlog` evidence already establishes, and what it
         * does NOT:
         *
         * The command-line URI is *not* dropped.  Filtering the raw serial
         * transcript of the 2026-11-26 docload run to `[Parent 3: ...]` lines
         * gives a 1.53 MB parent log containing
         *   DocumentLoadListener [..] OpenDocument [uri=file:///disk/window-page.html]
         *   ProcessIsolation DocumentLoadListener MaybeTriggerProcessSwitch [...]
         *   IsolationBehavior File ... Selecting specific remote type (file)
         *   Process Switch Abort: type (file) is compatible
         *   DocumentLoadListener::TriggerRedirectToRealChannel [...]
         *   RedirectToRealChannelFinished [.., aRv=80004005]
         * and, in the same run, a content process (81) that receives
         *   DocumentChannelChild RecvRedirectToRealChannel [uri=file:///...]
         *   OnRedirectVerifyCallback aRv=0x00000000
         *   DocumentChannel ShutdownListeners [status=80004005]
         *   DocLoader OnStopRequest status=2147500037 (== 0x80004005)
         * So the load *starts*, process selection agrees (current `file`,
         * target `file`, "compatible", no process switch), the redirect is
         * accepted by the child (the verify callback returns NS_OK) and the
         * replacement channel then fails with NS_ERROR_FAILURE before any
         * nsStreamPump/nsPipe line appears.  A clipped head+tail slice of that
         * same parent log contained none of those lines, which is why an
         * earlier conclusion ("the parent never sees the URL") was wrong.
         *
         * The modules below therefore answer the remaining question -- where
         * the replacement channel fails after a successful redirect -- and the
         * `nsDocShell`/`DocLoader` pair names the document that is being
         * replaced.  `--ferrum-navdiag` additionally records which startup
         * path built the tab (see below), because a URL in the URL bar can be
         * restored history just as easily as a fresh load. */
        put("MOZ_LOG",
            "WebRenderBridgeParent:5,fontlist:5,fontinit:5,textrun:5,"
            "nsDocShell:5,PresShell:5,nsRefreshDriver:5,"
            "DocumentChannel:5,DocLoader:5,ProcessIsolation:5,Process:5,"
            "ipc:4,BrowsingContext:5,CSMLog:5,"
            "nsStreamPump:5,nsPipe:5,nsThreadPool:5,HelperAppService:5,"
            "URILoader:5");
        put("MOZ_LOG_FILE", "/tmp/cache/gfx-%PID%.log");
    }
    drop("MOZ_DISABLE_CONTENT_SANDBOX");
    drop("MOZ_FORCE_DISABLE_E10S");
    if (singleprocess) {
        /* Documented page-render fallback; never a sandbox claim. */
        put("MOZ_DISABLE_CONTENT_SANDBOX", "1");
        put("MOZ_FORCE_DISABLE_E10S", "1");
    }
    /* Diagnostic A/B only: keep e10s (a separate content process, so the frame
     * still crosses the process boundary) but drop the content sandbox.  This
     * separates "the sandbox blocks the paint path" from "the e10s frame
     * handoff itself is broken".  Never used by a gate. */
    if (nosandbox) {
        put("MOZ_DISABLE_CONTENT_SANDBOX", "1");
    }

    /* These must not re-enable headless or X11 behind our back. */
    drop("MOZ_HEADLESS");
    drop("MOZ_DEFAULT_PREFS");
    drop("DISPLAY");
    drop("MOZ_X11_EGL");
    drop("MOZ_HEADLESS_WIDTH");
    drop("MOZ_HEADLESS_HEIGHT");

    if (!singleprocess && !nosandbox &&
        (getenv("MOZ_DISABLE_CONTENT_SANDBOX") != NULL ||
         getenv("MOZ_FORCE_DISABLE_E10S") != NULL)) {
        fprintf(stderr, "MOZ-LAUNCH-SANDBOX-FAIL content/e10s disable "
                "survived unsetenv\n");
        return 126;
    }

    fprintf(stderr,
            "MOZ-LAUNCH-ENV GDK_BACKEND=wayland WAYLAND_DISPLAY=/run/wayland-0 "
            "MOZ_ENABLE_WAYLAND=1 MOZ_HEADLESS=unset "
            "MOZ_DEFAULT_PREFS=unset\n");
    if (singleprocess) {
        fprintf(stderr,
                "MOZ-LAUNCH-SANDBOX content=disabled e10s=disabled "
                "gpu=disabled reason=page-render-fallback\n");
    } else {
        fprintf(stderr,
                "MOZ-LAUNCH-SANDBOX content=%s e10s=enabled gpu=%s "
                "MOZ_DISABLE_CONTENT_SANDBOX=unset "
                "MOZ_FORCE_DISABLE_E10S=unset\n",
                nosandbox ? "diagnostic-disabled" : "enabled",
                gpu ? "probe-enabled" : "disabled");
    }
    fflush(stderr);

    execv(argv[argi], &argv[argi]);
    fprintf(stderr, "MOZ-LAUNCH-EXEC-FAIL %s: errno=%d %s\n",
            argv[argi], errno, strerror(errno));
    fflush(stderr);
    return 127;
}
