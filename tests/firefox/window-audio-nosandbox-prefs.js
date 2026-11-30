// Headless audio PASS profile: run cubeb in-process instead of AudioIPC.
//
// Firefox forces media.cubeb.sandbox=true whenever the content sandbox is
// enabled, so this pref only takes effect together with
// `moz-launch --ferrum-no-content-sandbox`.  The headless audio gate therefore
// makes no content-sandbox claim; the sandboxed window-audio gate remains
// blocked at AudioIPC.  See tests/firefox/evidence-2026-11-30-audio-nss/.
user_pref("media.cubeb.sandbox", false);
