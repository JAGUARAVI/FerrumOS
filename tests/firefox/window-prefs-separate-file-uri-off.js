// A/B: route top-level file:// documents into the normal `web` content
// process instead of Firefox's dedicated `file:// Content` remote type.
// Diagnostic input for `make test-firefox-window-page`; the shipped profile
// does not set it.  It changes no sandbox level and no e10s setting: the
// document is still loaded in a level-3 sandboxed out-of-process content
// process, just the standard one.
user_pref("browser.tabs.remote.separateFileUriProcess", false);
