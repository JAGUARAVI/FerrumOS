// A/B control: does a broken Places database stop the initial navigation?
//
// The window-page run logs
//   PlacesUtils.sys.mjs: TypeError: can't access property
//   "executeBeforeShutdown", db is undefined
// which means the Places database never opened.  The tab and URL bar still
// show the fixture, but the parent never logs a document load for it and no
// content process is ever given the document.
//
// This file turns the Places-backed features off so the question is answered
// by measurement rather than by inference.  It is an *override* used only by
// an explicit FERRUM_FIREFOX_WINDOW_EXTRA_PREFS run; the shipped profile and
// both gates are unchanged.
user_pref("places.history.enabled", false);
user_pref("places.enabled", false);
user_pref("browser.sessionstore.resume_from_crash", false);
user_pref("browser.sessionstore.restore_on_demand", false);
user_pref("browser.startup.page", 0);
user_pref("browser.newtabpage.enabled", false);
user_pref("browser.newtab.preload", false);
user_pref("browser.tabs.warnOnClose", false);
