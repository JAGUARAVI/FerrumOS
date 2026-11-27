// Pref-bisection batch CHILD (diagnostic only; appended to the disposable
// profile by FERRUM_FIREFOX_WINDOW_EXTRA_PREFS).
//
// Re-aimed after the measured chain was established from the unclipped
// transcript (see docs/COMPAT.md, "Correction (2026-11-27)"):
//
//   parent: OpenDocument -> MaybeTriggerProcessSwitch -> TriggerRedirectToRealChannel
//   child : RecvRedirectToRealChannel -> OnRedirectVerifyCallback aRv=0  (accepts)
//           -> doContentSecurityCheck logs -> ShutdownListeners 0x80004005
//
// and nsStreamPump/nsPipe fire thousands of times in the parent and ZERO
// times in the file:// child.  So the break is the CONTENT CHILD's
// replacement-channel construction, before the async-copy stage.
//
// Deliberately SECURITY-NEUTRAL.  This batch contains no pref that weakens
// the sandbox, the file-URI origin policy, HTTPS-First, Fission or the
// separate file-content process.  A "fix" that only works by disabling one
// of those would not be a fix and must not be reported as one; this batch
// exists to find a value a normal Linux desktop Firefox also uses.
//
// Target layer: nsFileChannel::OpenContentStream / MakeFileInputStream,
// which is where the child's AsyncOpen dies before creating any pipe.  The
// only bare-NS_ERROR_FAILURE producers there are
//   * nsLocalFile::StatFile() -> NSRESULT_FOR_ERRNO() (an errno outside
//     Gecko's table), and
//   * do_GetService("@mozilla.org/mime;1") in MakeFileInputStream, whose
//     result is reused as the return value even when the stream opened.
// So the batch aims at the MIME/helper-app layer and at the file protocol
// handler registration, and nothing else.

// ---- MIME / content-type resolution on the file channel -------------------
// Prefer the built-in extension table and never consult a desktop MIME
// database or an external handler.  On this image the content process has no
// desktop MIME database, so an OS lookup is exactly the call that can fail.
user_pref("helpers.global_mime_types_file", "");
user_pref("helpers.private_mime_types_file", "");
user_pref("helpers.global_mailcap_file", "");
user_pref("helpers.private_mailcap_file", "");
user_pref("helpers.override_mime_types", false);
user_pref("browser.download.use_system_mime_types", false);

// ---- file protocol handler exposure --------------------------------------
// Keep the file handler internal to Gecko: do not divert a file:// document
// into an external-handler or download path.
user_pref("network.protocol-handler.external.file", false);
user_pref("network.protocol-handler.expose.file", true);
user_pref("network.protocol-handler.warn-external.file", false);

// ---- helper-app bookkeeping that must not claim the first load -----------
user_pref("browser.helperApps.neverAsk.openFile", "");
user_pref("browser.helperApps.neverAsk.saveToDisk", "");
user_pref("browser.download.manager.addToRecentDocs", false);

// ---- buffer sizing used by NS_NewPipe2 -----------------------------------
// These are the shipped Linux defaults; naming them makes the run's pipe
// geometry explicit rather than implicit.
user_pref("network.buffer.cache.size", 32768);
user_pref("network.buffer.cache.count", 24);
