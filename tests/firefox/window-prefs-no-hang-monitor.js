// Diagnostic A/B for the Firefox local-page blocker: turn off Firefox's
// content-process hang monitor, to test whether a process judged "hung" is
// being replaced while the document is handed to it.
//
// `dom.ipc.processHangMonitor` gates the parent/content hang-report channel
// (PProcessHangMonitor, dom/ipc/ProcessHangMonitor.cpp) and
// `dom.ipc.reportProcessHangs` gates the child's own hang detection.  Turning
// both off means a content process that stops responding for longer than
// `dom.ipc.reply.timeout` is not reported to the UI, so the "Wait / Stop
// script" path (and any automatic replacement that follows it) cannot fire.
//
// This is a diagnostic run, never the gate: the gate always uses the shipped
// profile.  It changes no sandbox level and no e10s setting.
user_pref("dom.ipc.processHangMonitor", false);
user_pref("dom.ipc.reportProcessHangs", false);
user_pref("browser.tabs.hangMonitor", false);
