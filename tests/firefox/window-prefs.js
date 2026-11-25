// Window-milestone preferences, appended to the disposable profile's user.js
// by tests/firefox/window_image.py.  This file is not passed through an
// environment variable: FerrumOS's live execve read_str_array() currently
// caps every argv/env string at 512 bytes (kernel/src/linux.rs,
// LINUX_PATH_MAX), while a single Linux env string may be much larger.  The
// profile user.js path avoids that ABI limit without a kernel change.
user_pref("ferrum.window.milestone", "m1");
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
