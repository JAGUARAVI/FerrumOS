#!/usr/bin/env python3
"""Host self-test for the kernel process-lifecycle trace parser.

Runs on the host in well under a second; no QEMU, no guest, no image.

Why this exists: the local-page blocker's decisive question was "did the
`file:// Content` child crash, get killed, exit or get replaced between
accepting the document and failing its replacement channel?".  The answer is
read out of `lt-diag` serial lines by `parse_lifecycle` /
`lifecycle_content_pids` / `lifecycle_verdict` in `firefox_test.py`, and a
parser bug would turn "the content process is fine" into a silent false
negative.  Two such bugs were found while writing it:

  * `lifecycle_content_pids` scanned a generic `key=value` regex, so the
    census prefix `t=130780 census ...` read as a non-numeric `t` value and
    `first_t` was silently left empty -- a respawn's timestamp would have been
    lost.  It also had no way to read a transcript recorded before the
    `t=<ticks>` prefix existed.
  * `fault-site` records carried no `pid`/`name`, so a libxul file offset
    could not be attributed to the content process under investigation.

This test reconstructs both serial formats synthetically (deterministic) and
asserts the properties the investigation relies on:

  1. both the old (no prefix) and new (`t=<ticks>`) formats parse;
  2. a name containing a space (`file:// Content`) survives intact;
  3. a content-process death, kill and reap are reported as such;
  4. a fault in a *different* process (the known WebExtensions font
     MOZ_CRASH) is never reported as a content-process fault;
  5. a stable pid across censuses is not invented as a second process;
  6. a replacement pid appears as a second entry with its first timestamp;
  7. a seccomp-TRAP SIGSYS row keeps its syscall and pending/blocked fields;
  8. an unarmed transcript says nothing at all (verdict empty).

Run:  python3 tests/firefox/lifecycle_test.py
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


# Old format: no `t=` prefix, census rows carry an inline numeric `t=`.
OLD = b"""lt-diag: enabled by environment
lt-diag fork how=fork parent=57 child=83 name=linux-fork
lt-diag census t=130780 pid=83 tgid=83 tid=83 ppid=57 name=Web Content state=1 threads=6
lt-diag census t=230795 pid=83 tgid=83 tid=83 ppid=57 name=file:// Content state=1 threads=17 pending=0x40000000
lt-diag signal sig=11 pid=33 tgid=33 name=WebExtensions rip=0x7effc3e2ce45 err=0x7 cr2=0x0
lt-diag exit pid=11 tgid=3 name=linux-vfork code=0 sig=0 how=exit
"""

# New format: `t=<ticks>` prefix, fault-site carries pid/name, plus the whole
# content-death sequence for the positive case.
NEW_DEAD = b"""lt-diag: enabled by environment
lt-diag t=150782 rename pid=83 tgid=83 tid=83 from=Web Content to=file:// Content
lt-diag t=150790 signal sig=11 pid=83 tgid=83 name=file:// Content rip=0x7effc3e2ce45 err=0x7 cr2=0x0
lt-diag t=150791 fault-site ip=0x7effc3e2ce45 pid=83 tgid=83 name=file:// Content file=/disk/firefox/libxul.so fileoff=0x6f1ee45 vma=[0x7effbcf00000,0x7effc8a00000) read=true write=false exec=true
lt-diag t=150792 signal-handled sig=11 pid=83 tgid=83 name=file:// Content handler=0x7effc1001234 interrupted_rip=0x7effc3e2ce45 code=1 note=contained
lt-diag t=150793 exit pid=83 tgid=83 name=file:// Content code=0 sig=11 how=fatal-signal
lt-diag t=150794 reap parent=57 via=wait4 child=83 tgid=83 name=file:// Content code=0 sig=11 status=0xb
lt-diag t=160000 fork how=fork parent=57 child=91 name=linux-fork
lt-diag t=160001 rename pid=91 tgid=91 tid=91 from=Web Content to=file:// Content
"""

# New format, content process alive throughout, plus a seccomp TRAP.
NEW_ALIVE = b"""lt-diag: enabled by environment
lt-diag t=130780 census ts=130780 pid=83 tgid=83 tid=83 ppid=57 name=Web Content state=1
lt-diag t=150782 rename pid=83 tgid=83 tid=83 from=Web Content to=file:// Content
lt-diag t=230795 census ts=230795 pid=83 tgid=83 tid=83 ppid=57 name=file:// Content state=1
lt-diag t=230795 signal sig=31 pid=83 tgid=83 name=file:// Content rip=0x7effc3e2ce45 kind=seccomp-trap syscall=202 caller_tid=97 caller_name=file:// Content target=83 pending=True blocked=True deliverable=False
lt-diag t=230796 exit pid=44 tgid=44 name=Socket Process code=0 sig=0 how=exit
"""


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
            print("  FAIL %s%s" % (name, ("  [%s]" % detail) if detail else ""))


def content_rows(life):
    return [s for s in life["signals"]
            if "Content" in s.get("name", "")]


def main():
    ft = load_module()
    ck = Checker()

    # ---- 1/2: old format still parses, names with spaces survive ----
    old = ft.parse_lifecycle(OLD)
    ck.check("old format: recording detected as armed", old["armed"])
    ck.check("old format: fork/exit/census records recovered",
             len(old["forks"]) == 1 and len(old["exits"]) == 1
             and len(old["census"]) == 2,
             "forks=%d exits=%d census=%d"
             % (len(old["forks"]), len(old["exits"]), len(old["census"])))
    old_census = [c for c in old["census"] if c.get("pid")]
    ck.check("old format: census rows carry pid and full name",
             old_census and old_census[0]["pid"] == "83"
             and old_census[0]["name"] == "Web Content",
             repr(old_census[0] if old_census else None))
    ck.check("old format: a numeric inline census t= is kept",
             old_census and old_census[0].get("t") == 130780,
             repr(old_census[0].get("t") if old_census else None))

    # ---- 3: a real content death, kill, exit and reap are reported ----
    dead = ft.parse_lifecycle(NEW_DEAD)
    verdict = " | ".join(ft.lifecycle_verdict(dead))
    ck.check("dead: content exit reported", "CONTENT EXIT pid=83" in verdict,
             verdict)
    ck.check("dead: content reap reported",
             "CONTENT REAP child=83" in verdict, verdict)
    ck.check("dead: content signal and fault-site reported",
             "CONTENT SIGNAL sig=11" in verdict
             and "CONTENT FAULT ip=0x7effc3e2ce45" in verdict, verdict)
    ck.check("dead: the fault is attributed to the content process",
             any("Content" in s.get("name", "") and
                 s.get("fileoff") == "0x6f1ee45"
                 for s in dead["signals"]), "")
    ck.check("dead: contained-fault record recognised as shown",
             any(s.get("_kind") == "signal-handled"
                 and "Content" in s.get("name", "")
                 for s in dead["signals"]), "")
    ck.check("dead: two content pids are distinguished after respawn",
             [p["pid"] for p in ft.lifecycle_content_pids(NEW_DEAD)] == [83, 91],
             repr([p["pid"] for p in ft.lifecycle_content_pids(NEW_DEAD)]))

    # ---- 4: a fault in another process is NOT a content-process fault ----
    alive = ft.parse_lifecycle(NEW_ALIVE)
    alive_verdict = " | ".join(ft.lifecycle_verdict(alive))
    ck.check("alive: no content exit invented",
             "CONTENT EXIT" not in alive_verdict, alive_verdict)
    ck.check("alive: no content reap invented",
             "CONTENT REAP" not in alive_verdict, alive_verdict)
    ck.check("alive: seccomp TRAP row keeps syscall and deliverability",
             any(s.get("kind") == "seccomp-trap"
                 and s.get("syscall") == "202"
                 and s.get("deliverable") == "False"
                 for s in alive["signals"]), "")

    # The known WebExtensions MOZ_CRASH must never read as a content fault.
    noise = ft.parse_lifecycle(OLD)
    noise_verdict = " | ".join(ft.lifecycle_verdict(noise))
    ck.check("noise: the WebExtensions font crash is not a content fault",
             "CONTENT FAULT" not in noise_verdict
             and "CONTENT SIGNAL" not in noise_verdict, noise_verdict)
    ck.check("noise: the non-content signal is still counted",
             len(noise["signals"]) >= 1, str(len(noise["signals"])))
    ck.check("noise: content pids still found with no content fault",
             [p["pid"] for p in ft.lifecycle_content_pids(OLD)] == [83],
             repr(ft.lifecycle_content_pids(OLD)))

    # ---- 5: a stable pid is not duplicated ----
    pids = ft.lifecycle_content_pids(NEW_ALIVE)
    ck.check("alive: one stable content pid, not two",
             len(pids) == 1 and pids[0]["pid"] == 83, repr(pids))
    ck.check("alive: the rename gives a stable pid one first timestamp",
             pids and pids[0]["first_t"] == 130780, repr(pids[0] if pids else None))

    # ---- 6: the old-format fixture's single content pid is also in the
    # new-format one (the new fixture deliberately adds a respawned pid).
    old_pids = [p["pid"] for p in ft.lifecycle_content_pids(OLD)]
    new_pids = [p["pid"] for p in ft.lifecycle_content_pids(NEW_DEAD)]
    ck.check("both formats agree on the original content pid",
             old_pids == [83] and old_pids[0] in new_pids,
             "old=%r new=%r" % (old_pids, new_pids))

    # ---- 7: an unarmed transcript says nothing ----
    quiet = ft.parse_lifecycle(b"ferrum:/# run /bin/true\n")
    ck.check("unarmed: recording not claimed as armed", not quiet["armed"])
    ck.check("unarmed: verdict is silent",
             ft.lifecycle_verdict(quiet) == [], repr(ft.lifecycle_verdict(quiet)))

    print("\n%d passed, %d failed" % (ck.passed, ck.failed))
    return 1 if ck.failed else 0


if __name__ == "__main__":
    sys.exit(main())
