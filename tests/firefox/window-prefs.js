// Window-milestone preferences, appended to the disposable profile's user.js
// by tests/firefox/window_image.py.  This file is not passed through an
// environment variable: FerrumOS's live execve read_str_array() currently
// caps every argv/env string at 512 bytes (kernel/src/linux.rs,
// LINUX_PATH_MAX), while a single Linux env string may be much larger.  The
// profile user.js path avoids that ABI limit without a kernel change.
user_pref("ferrum.window.milestone", "m1");
// Real Linux content sandbox level 3: seccomp-bpf plus broker-mediated
// filesystem reads/writes (level 2/3 are the supported Linux levels; level 1
// was removed upstream, and the default 4 needs user namespaces/chroot which
// this kernel does not implement).  The harness asserts the content process's
// /proc/<pid>/status Seccomp: 2 and the MOZ_SANDBOX_LOGGING serial lines.
user_pref("security.sandbox.content.level", 3);
// The NSS client-auth gate stages one personal certificate with its private
// key in key4.db; NSS must select it without a UI prompt.  Ordinary server
// certificate verification is unchanged.
user_pref("security.default_personal_cert", "Select Automatically");
user_pref("media.cubeb.sandbox", true);
// Disposable test profile: media fixtures and page-load gates start muted
// autoplay without a synthetic click; playback still needs the real decoders.
user_pref("media.autoplay.default", 0);
user_pref("media.autoplay.blocking_policy", 0);
// Diagnostic-only content-viewport probe (FERRUM_FIREFOX_PAGE_DIMS=1): the
// probe fixture reports window.innerWidth/Height from the content process via
// dump(), which needs this pref.  Harmless in the gate path, which never loads
// the probe fixture.
user_pref("browser.dom.window.dump.enabled", true);
// The image stages its fonts under /disk/fonts and fontconfig under
// /disk/etc/fonts, which are not part of Firefox's generic read policy for
// this non-/usr prefix.  Allow reads only; writes stay denied.
//
// `/disk/window-page.html` is the local-page gate fixture.  A top-level
// `file://` load normally runs in a `file` content process, and Firefox
// already gives that remote type a global read policy
// (SandboxBrokerPolicyFactory::GetContentPolicy's aFileProcess branch adds
// AddTree(rdonly, "/")).  The explicit entry is therefore a no-op on that
// path, but it is the actual allowance when the page is loaded in a normal
// `web` content process (`browser.tabs.remote.separateFileUriProcess=false`
// control run) and it makes a broker denial unambiguous in either case.
user_pref("security.sandbox.content.read_path_whitelist",
          "/disk/fonts/,/disk/etc/fonts/,/disk/etc/fonts.conf,/tmp/fc-cache/,/disk/window-page.html,/disk/window-input.html");
user_pref("security.sandbox.content.write_path_whitelist",
          "/tmp/fc-cache/,/tmp/cache/");
// Software-rendered TCG: stop CSS shimmer animations and bound the refresh
// driver so a loading page does not spend the whole vCPU repainting.  These
// are disposable-window test-profile prefs; KVM/hardware runs can lift them.
user_pref("ui.prefersReducedMotion", 1);
user_pref("layout.frame_rate", 30);
user_pref("gfx.webrender.software", true);
user_pref("gfx.webrender.software.opengl", false);
user_pref("gfx.webrender.compositor", false);
user_pref("gfx.webrender.compositor.force-enabled", false);
user_pref("gfx.webrender.fallback.software", true);
user_pref("layers.acceleration.disabled", true);
user_pref("webgl.disabled", true);
user_pref("media.hardware-video-decoding.enabled", false);
user_pref("widget.wayland.fractional-scale.enabled", false);
user_pref("widget.wayland.session-management.enabled", false);
user_pref("widget.gtk.global-menu.wayland.enabled", false);
// QEMU user-net has no globally routable IPv6 and the gate's external loads
// use the slirp IPv4 DNS (10.0.2.3).  Without these, Firefox's AAAA/DoH/QUIC
// attempts turn an otherwise working external HTTPS load into "Problem
// loading page" (verified on https://example.com and https://www.youtube.com).
user_pref("network.dns.disableIPv6", true);
user_pref("network.trr.mode", 5);
user_pref("network.http.http3.enable", false);
user_pref("browser.startup.page", 0);
user_pref("browser.newtabpage.enabled", false);
user_pref("browser.startup.homepage", "about:blank");
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.window.width", 1024);
user_pref("browser.window.height", 720);
user_pref("browser.tabs.inTitlebar", 1);
user_pref("toolkit.legacyUserProfileCustomizations.stylesheets", false);
// Firefox 160 shows a first-run Terms-of-Use / data-reporting window-modal
// dialog.  Its subdialog content does not paint on the M1 Wayland compositor,
// leaving only the 50% #window-modal-dialog::backdrop over the page.  These
// are the same bypasses Firefox's own remote test harness uses; they keep the
// window usable and do not alter page rendering.
user_pref("termsofuse.bypassNotification", true);
user_pref("termsofuse.acceptedVersion", 4);
user_pref("termsofuse.acceptedDate", "1");
user_pref("termsofuse.firstAcceptedDate", "1");
user_pref("datareporting.policy.dataSubmissionPolicyBypassNotification", true);
user_pref("datareporting.policy.dataSubmissionPolicyAcceptedVersion", 2);
user_pref("datareporting.policy.dataSubmissionPolicyNotifiedTime", "1");
