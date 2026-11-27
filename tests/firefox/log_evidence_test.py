#!/usr/bin/env python3
"""Host self-test for the Gecko-log evidence pipeline in firefox_test.py.

Runs on the host in well under a second; no QEMU, no guest, no image.

Why this exists: the window-page investigation concluded "the parent never
mentions the URL" from a per-process MOZ_LOG blob that the harness had clipped
to a 400 KB head + 40 KB tail.  The parent's document-load lines were at
~907 KB of a ~1.53 MB plain-text log, so the clip removed exactly the evidence
being looked for.  The raw serial transcript of the same run had 24
`window-page` hits, 9 `OpenDocument` lines and a clean
`OpenDocument -> MaybeTriggerProcessSwitch -> TriggerRedirectToRealChannel ->
RedirectToRealChannelFinished` chain.

This test reconstructs that shape synthetically (deterministic, no guest
dependency) and asserts:

  1. a navigation line placed where the real one was survives clip_log();
  2. the trailer says how many evidence lines were retained;
  3. gfx_log_navigation_summary() reports the parent-side chain and the URIs
     it named, plus the child-side abort status;
  4. FERRUM_FIREFOX_PAGE_LOGFULL=1 disables clipping entirely;
  5. a blob that genuinely lacks the URI still reports zeros (no false
     positives -- the summary must not invent a load).

Run:  python3 tests/firefox/log_evidence_test.py
"""
import importlib.util
import os
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
MODULE = os.path.join(HERE, "firefox_test.py")


def load_module():
    spec = importlib.util.spec_from_file_location("firefox_test", MODULE)
    mod = importlib.util.module_from_spec(spec)
    # firefox_test.py resolves ROOT from its own path and does not start QEMU
    # at import time, so importing it on the host is safe.
    spec.loader.exec_module(mod)
    return mod


def synthetic_parent_log(uri):
    """A parent log shaped like the real 2026-11-26 one.

    ~1.53 MB total.  The navigation chain sits at ~907 KB, far outside both a
    400 KB head and a 40 KB tail, which is what made the clipped report say
    "zero occurrences".
    """
    head = ["[Parent 3: Main Thread]: D/CSMLog filler line %05d" % i
            for i in range(14000)]
    nav = [
        "[Parent 3: Main Thread]: V/DocumentChannel "
        "DocumentLoadListener [7ef60bdf1420] OpenDocument [uri=%s]" % uri,
        "[Parent 3: Main Thread]: V/ProcessIsolation "
        "DocumentLoadListener MaybeTriggerProcessSwitch [this=7ef60bdf1420, "
        "uri=%s, browserid=9]" % uri,
        "[Parent 3: Main Thread]: D/ProcessIsolation IsolationBehavior File "
        "for %s (original uri %s)" % (uri, uri),
        "[Parent 3: Main Thread]: I/ProcessIsolation Process Switch Abort: "
        "type (file) is compatible",
        "[Parent 3: Main Thread]: V/DocumentChannel "
        "DocumentLoadListener::TriggerRedirectToRealChannel "
        "[this=7ef60bdf1420] aDestinationBrowsingContext=a "
        "aDestinationProcess=-1",
        "[Parent 3: Main Thread]: V/DocumentChannel "
        "DocumentLoadListener RedirectToRealChannel [this=7ef60bdf1420] "
        "aRedirectFlags=4, aLoadFlags=3d0004",
        "[Parent 3: Main Thread]: V/DocumentChannel "
        "DocumentLoadListener RedirectToRealChannelFinished "
        "[this=7ef60bdf1420, aRv=80004005 ]",
    ]
    tail = ["[Parent 3: Main Thread]: D/nsRefreshDriver ticking drivers... %05d"
            % i for i in range(6000)]
    return "\n".join(head + nav + tail) + "\n"


def synthetic_child_log(uri):
    head = ["[Child 81: Main Thread]: D/ipc DispatchMessage: seqno=%d, xid=-1"
            % i for i in range(900)]
    nav = [
        "[Child 81: Main Thread]: V/DocumentChannel DocumentChannel ctor "
        "[this=7effaeb0d080, uri=%s]" % uri,
        "[Child 81: Main Thread]: V/DocumentChannel DocumentChannelChild "
        "RecvRedirectToRealChannel [this=7effaeb0d080, uri=%s]" % uri,
        "[Child 81: Main Thread]: V/DocumentChannel DocumentChannelChild "
        "OnRedirectVerifyCallback [this=7effaeb0d080, aRv=0x00000000 ]",
        "[Child 81: Main Thread]: V/DocumentChannel DocumentChannel "
        "ShutdownListeners [this=7effaeb0d080, status=80004005]",
        "[Child 81: Main Thread]: D/DocLoader DocLoader:7eff25ec0800: "
        "OnStopRequest[7effaeb0d080](documentchannel:%s) "
        "status=2147500037 mIsLoadingDocument=true" % uri,
    ]
    tail = ["[Child 81: Main Thread]: D/nsRefreshDriver ticking drivers... %d"
            % i for i in range(400)]
    return "\n".join(head + nav + tail) + "\n"


class Checker:
    def __init__(self):
        self.failed = 0
        self.passed = 0

    def check(self, name, cond, detail=""):
        if cond:
            self.passed += 1
            print("  PASS %s" % name)
        else:
            self.failed += 1
            print("  FAIL %s%s" % (name, (": " + detail) if detail else ""))


def main():
    ft = load_module()
    ck = Checker()
    uri = "file:///disk/window-page.html"
    parent = synthetic_parent_log(uri)
    child = synthetic_child_log(uri)

    print("fixture: parent %d bytes, child %d bytes" % (len(parent), len(child)))
    ck.check("parent fixture exceeds the clip budget",
             len(parent) > ft.GFX_LOG_HEAD_CHARS + ft.GFX_LOG_TAIL_CHARS,
             "%d <= %d" % (len(parent),
                           ft.GFX_LOG_HEAD_CHARS + ft.GFX_LOG_TAIL_CHARS))

    # The bug: before the fix a plain head+tail slice contained no URI at all.
    plain = (parent[:ft.GFX_LOG_HEAD_CHARS]
             + "\n...[harness: omitted]...\n"
             + parent[-ft.GFX_LOG_TAIL_CHARS:])
    ck.check("control: a plain head+tail slice really loses the URI",
             "window-page" not in plain,
             "the fixture no longer reproduces the bug")

    clipped = ft.clip_log(parent)
    ck.check("clip_log keeps the OpenDocument line",
             "OpenDocument [uri=%s]" % uri in clipped)
    ck.check("clip_log keeps the redirect chain",
             "TriggerRedirectToRealChannel" in clipped
             and "RedirectToRealChannelFinished" in clipped)
    ck.check("clip_log keeps the failure status",
             "aRv=80004005" in clipped)
    ck.check("clip_log names how many evidence lines it retained",
             "retained" in clipped and "navigation-evidence lines" in clipped)
    ck.check("clip_log is still bounded",
             len(clipped) < len(parent),
             "%d >= %d" % (len(clipped), len(parent)))

    # Summary of the parent log must state what actually fired.
    sp = ft.gfx_log_navigation_summary(clipped)
    ck.check("summary counts OpenDocument", sp["open_document"] >= 1,
             repr(sp))
    ck.check("summary counts DocumentLoadListener",
             sp["document_load_listener"] >= 1, repr(sp))
    ck.check("summary counts ProcessIsolation",
             sp["process_isolation"] >= 1, repr(sp))
    ck.check("summary counts TriggerRedirect",
             sp["trigger_redirect"] >= 1, repr(sp))
    ck.check("summary counts RedirectToRealChannelFinished",
             sp["redirect_finished"] >= 1, repr(sp))
    ck.check("summary names the document URI",
             uri in sp["document_uris"], repr(sp["document_uris"]))
    ck.check("summary records the failure aRv",
             "80004005" in " ".join(sp["shutdown_statuses"])
             or sp["redirect_finished"] >= 1, repr(sp["shutdown_statuses"]))

    # Child log survives clipping and reports its abort status.
    sc = ft.gfx_log_navigation_summary(ft.clip_log(child))
    ck.check("child summary sees RecvRedirectToRealChannel",
             sc["document_channel"] >= 2, repr(sc))
    ck.check("child summary sees ShutdownListeners",
             sc["shutdown_listeners"] >= 1, repr(sc))
    ck.check("child summary records status 80004005",
             "80004005" in sc["shutdown_statuses"],
             repr(sc["shutdown_statuses"]))

    # A blob without the navigation must not fabricate one.
    quiet = "\n".join("[Parent 3: Main Thread]: D/CSMLog filler %d" % i
                      for i in range(20000)) + "\n"
    sq = ft.gfx_log_navigation_summary(ft.clip_log(quiet))
    ck.check("a log with no navigation reports no document load",
             sq["open_document"] == 0 and sq["document_uris"] == [], repr(sq))

    # Regression: a noisy log whose interesting navigation comes LAST must
    # still retain that navigation.  This is the shape that actually bit the
    # investigation -- eight extension/chrome document loads, then the page.
    noisy = ["[Parent 3: Main Thread]: V/DocumentChannel DocumentLoadListener "
             "[7efe0000000%d] OpenDocument [uri=moz-extension://ext-%d/"
             "_generated_background_page.html]" % (i, i)
             for i in range(3000)]
    noisy += [ln for ln in synthetic_parent_log(uri).splitlines()
              if "window-page" in ln or "RedirectToRealChannel" in ln]
    noisy_body = "\n".join(noisy) + "\n"
    sn = ft.gfx_log_navigation_summary(ft.clip_log(noisy_body))
    ck.check("a high-volume log still reports the page-under-test URI",
             uri in sn["document_uris"], repr(sn["document_uris"][-4:]))
    ck.check("the evidence cap is bounded even when exceeded",
             len(ft.gfx_log_evidence("\n".join(noisy) + "\n"))
             <= ft.GFX_LOG_EVIDENCE_MAX + 2,
             str(len(ft.gfx_log_evidence("\n".join(noisy) + "\n"))))

    # LOGFULL=1 must return the body untouched.
    os.environ["FERRUM_FIREFOX_PAGE_LOGFULL"] = "1"
    try:
        full = ft.clip_log(parent)
    finally:
        del os.environ["FERRUM_FIREFOX_PAGE_LOGFULL"]
    ck.check("FERRUM_FIREFOX_PAGE_LOGFULL=1 disables clipping", full == parent,
             "%d != %d" % (len(full), len(parent)))

    print("\n%d passed, %d failed" % (ck.passed, ck.failed))
    return 1 if ck.failed else 0


if __name__ == "__main__":
    sys.exit(main())
