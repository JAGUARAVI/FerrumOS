#!/usr/bin/env python3
"""FerrumOS native POSIX shell core (M1) regression.

Runs builtin/parser/expansion scripts through the native `/bin/sh` (int 0x80,
native syscall table) and through dash as a Linux-ABI oracle, comparing stdout
and exit status.  Also proves real native pipelines/redirections with
`/bin/shtool`, argv/envp passing (SYS_SPAWN_EX) and dup2.

The FFS2 image is a copy of build/ferrum-bios.img with:
  * tests/shell/*.sh                    -> /disk/shell/*.sh
  * host dash + ld-linux + libc         -> /disk/bin/dash, /disk/lib64, /disk/lib
  * /bin/sh and /bin/shtool are in the embedded initrd already.

One QEMU boot runs the whole matrix (TCG is slow).  Markers BEGIN-<name> and
END-<name> delimit the comparable region so shell prompts and kernel
"run: pid ... exited" lines cannot contaminate the oracle diff.
"""
from __future__ import annotations

import os
import re
import shutil
import struct
import subprocess
import sys
import tempfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
BUILD = os.path.join(ROOT, "build")
BASE_IMAGE = os.path.join(BUILD, "ferrum-bios.img")
LOG = os.path.join(BUILD, "test-shell.log")
SCRIPT_DIR = os.path.join(ROOT, "tests", "shell")

sys.path.insert(0, os.path.join(ROOT, "tests", "nativejs"))
from native_qemu import Qemu  # noqa: E402
from prepare_image import put_files  # noqa: E402


class ImageBuilder:
    def __init__(self) -> None:
        self.work = tempfile.mkdtemp(prefix="ferrum-shell-")
        self.image = os.path.join(self.work, "shell.img")
        shutil.copyfile(BASE_IMAGE, self.image)
        self.files: list[tuple[str, str]] = []

    def put(self, host: str, guest: str) -> None:
        self.files.append((host, guest))

    def flush(self) -> None:
        put_files(self.image, self.files)
        self.files.clear()

    def close(self) -> None:
        shutil.rmtree(self.work, ignore_errors=True)


def make_image() -> ImageBuilder:
    hostfs = os.path.join(ROOT, "hostfs", "target", "release", "hostfs")
    if not os.path.exists(hostfs):
        env = dict(os.environ)
        env["PATH"] = env.get("HOME", "/root") + "/.cargo/bin:" + env.get("PATH", "")
        subprocess.run(["cargo", "build", "--release"], cwd=os.path.join(ROOT, "hostfs"),
                       check=True, env=env, stdout=subprocess.DEVNULL)
    img = ImageBuilder()
    for name in sorted(os.listdir(SCRIPT_DIR)):
        if name.endswith(".sh"):
            img.put(os.path.join(SCRIPT_DIR, name), "/shell/" + name)
    dash = shutil.which("dash") or "/usr/bin/dash"
    ld_so = os.path.realpath("/lib64/ld-linux-x86-64.so.2")
    libc = "/lib/x86_64-linux-gnu/libc.so.6"
    for host, guest in ((dash, "/bin/dash"),
                        (ld_so, "/lib64/ld-linux-x86-64.so.2"),
                        (libc, "/lib/libc.so.6")):
        if not os.path.exists(host):
            raise RuntimeError(f"missing oracle component {host}")
        img.put(host, guest)
    if shutil.which("gcc") is None:
        raise RuntimeError("gcc is required for the static dash launcher")
    launcher = os.path.join(img.work, "exec-dash")
    subprocess.run(
        ["gcc", "-static", "-O2", "-no-pie",
         os.path.join(SCRIPT_DIR, "exec_dash.c"), "-o", launcher],
        check=True,
    )
    img.put(launcher, "/bin/exec-dash")
    img.flush()
    return img


def normalize(data: bytes) -> str:
    text = data.decode("utf-8", "replace").replace("\r\n", "\n").replace("\r", "\n")
    # FFS2 emits a per-commit trace line from the kernel write path.  It is
    # not command stdout, but it interleaves with it; generation counters
    # differ between the native and dash runs, so compare only shell output.
    lines = [
        line for line in text.splitlines()
        if not line.lstrip().startswith("ffs2: commit gen=")
        and not line.lstrip().startswith("ffs2: slow commit")
        and not line.lstrip().startswith("ata0m: first DMA write ok")
    ]
    return "\n".join(lines)


def segment(out: str, name: str) -> str:
    begin = f"BEGIN-{name}"
    end = f"END-{name}"
    i = out.find(begin)
    j = out.find(end, i + len(begin)) if i >= 0 else -1
    if i < 0 or j < 0:
        return ""
    line_start = out.rfind("\n", 0, i) + 1
    body = out[line_start:j + len(end)]
    return body


def exit_status(out: str, kind: str) -> int | None:
    pat = rb"run: pid \d+ exited \((\d+)\)" if kind == "native" else rb"linux: pid \d+ exited \((\d+)\)"
    m = re.findall(pat, out.encode("utf-8", "replace"))
    return int(m[-1]) if m else None


def main() -> int:
    if not os.path.exists(BASE_IMAGE):
        print("missing build/ferrum-bios.img; run make")
        return 2
    if shutil.which("dash") is None:
        print("test-shell: host dash not found (needed as oracle)")
        return 2
    img = make_image()
    transcript = []
    failures = []
    try:
        q = Qemu(img.image, timeout=900.0)
        try:
            if not q.wait_for(b"FerrumOS shell", timeout=300):
                raise RuntimeError("no FerrumOS shell prompt")
            q.wait_prompt(60)

            # Parser/expansion unit tests compiled into the native shell.
            out = normalize(q.run("run /bin/sh --selftest", timeout=300))
            transcript.append(out)
            print(out)
            if "SHELL SELFTEST OK" not in out:
                failures.append("native sh --selftest did not report OK")

            scripts = ["builtins", "parse", "expand", "redir", "heredoc", "status", "cwd", "control", "source", "features"]
            for name in scripts:
                nout = normalize(q.run(f"run /bin/sh /disk/shell/{name}.sh", timeout=600))
                transcript.append(nout)
                print(nout)
                dout = normalize(q.run(f"linux /disk/bin/exec-dash /disk/shell/{name}.sh", timeout=900))
                transcript.append(dout)
                print(dout)
                nseg = segment(nout, name)
                dseg = segment(dout, name)
                if not nseg:
                    failures.append(f"{name}: native marker missing")
                if not dseg:
                    failures.append(f"{name}: dash marker missing")
                if nseg and dseg and nseg != dseg:
                    failures.append(f"{name}: native output differs from dash oracle")
                    print(f"--- native/{name} ---\n{nseg}\n--- dash/{name} ---\n{dseg}")
                ns = exit_status(nout, "native")
                ds = exit_status(dout, "dash")
                if ns is None or ds is None:
                    failures.append(f"{name}: exit status not reported (native={ns}, dash={ds})")
                elif ns != ds:
                    failures.append(f"{name}: status {ns} != dash {ds}")

            # Native-only execution: SYS_SPAWN_EX argv/envp, fd inheritance,
            # concurrent external pipelines, background + wait, dup2.
            native_cases = [
                ('/bin/shtool args one "two three"',
                 ["ARG[0]=/bin/shtool", "ARG[1]=args", "ARG[2]=one", "ARG[3]=two three"], 0),
                ("X=envval; export X; /bin/shtool getenv X", ["envval"], 0),
                ("echo data | /bin/shtool cat", ["data"], 0),
                ('printf "a\\nb\\n" | /bin/shtool upper', ["A", "B"], 0),
                ('printf "x\\n" | /bin/shtool cat | /bin/shtool upper', ["X"], 0),
                ("/bin/shtool emit 3 x | /bin/shtool cat | /bin/shtool upper",
                 ["X", "X", "X"], 0),
                ("/bin/shtool stderr ext-err > /disk/ext-e 2>&1; /bin/shtool cat < /disk/ext-e",
                 ["ext-err"], 0),
                ("/bin/shtool exit 7", [], 7),
                ("echo hi > /disk/ext-r; /bin/shtool cat < /disk/ext-r", ["hi"], 0),
                ("/bin/shtool emit 1 bg & wait; echo waited", ["bg", "waited"], 0),
                ("cd /disk; /bin/shtool pwd", ["/disk"], 0),
                ('type echo; command -v /bin/shtool; eval "echo evaled"; f() { echo fn; }; type f',
                 ["echo is a shell builtin", "/bin/shtool", "evaled", "f is a function"], 0),
                ("umask", ["0022"], 0),
                ("exec /bin/shtool args x",
                 ["ARG[0]=/bin/shtool", "ARG[1]=args", "ARG[2]=x"], 0),
                ("export EXEC_TOKEN=exec-env; exec /bin/shtool getenv EXEC_TOKEN",
                 ["exec-env"], 0),
                ("/disk/bin/exec-dash /disk/shell/status.sh",
                 ["BEGIN-status", "t=0", "f=1", "n=1", "sub=7", "ret=3",
                  "if=0", "END-status"], 5),
                ("nosuchcommand", [], 127),
                ("help",
                 ["FerrumOS sh help", "Builtins (", "External commands in PATH",
                  "clear", "help NAME"], 0),
                ("help cd", ["cd: cd [DIR|-]"], 0),
                ("help clear", ["clear: clear"], 0),
                ("help ls", ["ls: ls [-a] [-l] [PATH...]"], 0),
                ("help zzz-no-such-command-zzz",
                 ["no such builtin or PATH command"], 1),
                ("clear > /tmp/clear-bytes; wc /tmp/clear-bytes",
                 ["0 1 11 /tmp/clear-bytes"], 0),
                ("printf \"exit\\n\" | /bin/sh -i > /tmp/uxp; printf \"UX-PROMPT:\"; cat /tmp/uxp; echo",
                 ["ferrum:root@ferrum:~# "], 0),
                ("export PS1=\"UX> \"; printf \"zzz-no-such-command-zzz\\nexit\\n\" | /bin/sh -i",
                 ["hint: run 'help'"], 127),
                ("/bin/sh /disk/shell/ux_prompt.sh",
                 ["[1]# ", "status=1", "UX-PROMPT-END"], 0),
                ("export PS1=\"P> \"; printf \"echo hi\\nexit\\n\" | /bin/sh -i",
                 ["P> ", "hi"], 0),
                ("export PS1=\"H> \"; printf \"echo one\\necho two\\nhistory\\nexit\\n\" | /bin/sh -i",
                 ["1  echo one", "2  echo two", "3  history"], 0),
                ("export PS1=\"\\\\w\\\\$ \"; printf \"exit\\n\" | /bin/sh -i",
                 ["~# "], 0),
                ('trap "echo trap-ran" EXIT; echo before',
                 ["before", "trap-ran"], 0),
                ('trap "echo trap-exit" EXIT; exit 7',
                 ["trap-exit"], 7),
                ("readonly R=one; R=two; echo unreachable",
                 ["is read only"], 2),
                ("readonly R=one; unset R; echo unreachable",
                 ["is read only"], 2),
                ('alias echo="echo ALIAS"; type -a echo; unalias echo',
                 ["echo is an alias for 'echo ALIAS'", "echo is a shell builtin"], 0),
                ("hash shtool; hash; hash -r; hash",
                 ["shtool /bin/shtool"], 0),
                ("cd /disk; pushd /; dirs; popd; pwd",
                 ["/ /disk", "/disk"], 0),
                ('getopts "ab:" o -a; echo "$? $o $OPTIND"',
                 ["0 a 2"], 0),
                ('trap "echo t" EXIT; trap; trap - EXIT; echo trap-cleared',
                 ["trap -- 'echo t' EXIT", "trap-cleared"], 0),
                ('alias a="echo A"; alias b="echo B"; unalias -a; alias; echo unalias-all',
                 ["unalias-all"], 0),
                ("local x=1",
                 ["not in a function"], 2),
            ]
            for script, needles, want in native_cases:
                cmd = "run /bin/sh -c '" + script.replace("'", "'\\''") + "'"
                out = normalize(q.run(cmd, timeout=600))
                transcript.append(out)
                print(out)
                for n in needles:
                    if n not in out:
                        failures.append(f"native case {script!r}: missing {n!r}")
                got = exit_status(out, "native")
                if got != want:
                    failures.append(f"native case {script!r}: status {got} != {want}")

            q.send("shutdown")
            time.sleep(1)
        finally:
            q.close()
    finally:
        with open(LOG, "w") as f:
            f.write("\n--- step ---\n".join(transcript))
        img.close()

    print()
    print("Native POSIX shell core M1")
    if failures:
        for f in failures:
            print("  FAIL", f)
        print("  RESULT: FAIL")
        print(f"  log: {LOG}")
        return 1
    print("  PASS lexer/parser/expansion selftest")
    print("  PASS builtins match dash oracle (stdout + status)")
    print("  PASS pipelines/redirections/heredocs/external native programs")
    print("  PASS SYS_SPAWN_EX argv/envp/stdin/stdout/stderr + SYS_DUP2")
    print("  RESULT: PASS")
    print(f"  log: {LOG}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
