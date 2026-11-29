#!/usr/bin/env python3
"""Reproduce the kernel layout/stack/bounds-check numbers in REPORT.md.

Usage:
  python3 prototypes/analyze_kernel.py types  PATH_TO_print-type-sizes.txt
  python3 prototypes/analyze_kernel.py stack  PATH_TO_kernel.elf [BUDGET_BYTES]
  python3 prototypes/analyze_kernel.py bounds PATH_TO_kernel.elf
  python3 prototypes/analyze_kernel.py path   PATH_TO_kernel.elf FUNCTION

The kernel ELF is `kernel/target/x86_64-unknown-none/release/ferrum-kernel`.
The type-sizes file is produced by a nightly build with
`-Zprint-type-sizes`; the flag writes to stdout.

`stack` is a *conservative static estimate*: it sums every `sub $N,%rsp` in a
function and follows direct `call` edges.  It is not a runtime high-water mark.
Indirect calls, tail calls and recursion are not modelled, so use it to find
functions worth measuring, not as proof of overflow.
"""

import collections
import re
import subprocess
import sys


def types(path):
    rows = []
    cur = None
    fields = []
    for line in open(path, errors="replace"):
        m = re.match(r"print-type-size type: `(.*)`: (\d+) bytes, alignment: (\d+) bytes", line)
        if m:
            if cur is not None:
                rows.append((cur[0], cur[1], cur[2], fields))
            cur = (m.group(1), int(m.group(2)), int(m.group(3)))
            fields = []
            continue
        m = re.match(r"print-type-size\s+field `(.*)`: (\d+) bytes", line)
        if m and cur is not None:
            fields.append((m.group(1), int(m.group(2))))
        m = re.match(r"print-type-size\s+padding: (\d+) bytes", line)
        if m and cur is not None:
            fields.append(("<padding>", int(m.group(1))))
    if cur is not None:
        rows.append((cur[0], cur[1], cur[2], fields))
    return rows


def cmd_types(path):
    rows = types(path)
    rows.sort(key=lambda r: r[1], reverse=True)
    print(f"{len(rows)} types")
    print("\nLargest types:")
    for name, size, align, _ in rows[:30]:
        print(f"{size:9d} B  align {align:3d}  {name[:110]}")
    print("\nSelected layouts:")
    for name in (
        "sched::Task",
        "net::NetState",
        "net::Socket",
        "pipe::Pipe",
        "linux::SigState",
        "linux::Epoll",
        "mount::Mount",
        "mount::FsImpl",
        "ahci::Controller",
        "net::HttpResponse",
        "sched::fdtable::OpenFile",
        "linux::Vma",
    ):
        for got, size, align, fields in rows:
            if got == name:
                print(f"\n{name}: {size} B, align {align}")
                for f, n in fields:
                    print(f"  {f:<28} {n:6d} B")
                break


def disassemble(elf):
    out = subprocess.run(
        ["objdump", "-d", "--no-show-raw-insn", elf],
        check=True,
        stdout=subprocess.PIPE,
        text=True,
        errors="replace",
    ).stdout
    stack = {}
    edges = collections.defaultdict(set)
    bounds = collections.Counter()
    cur = None
    for line in out.splitlines():
        m = re.match(r"^([0-9a-f]+) <(.+)>:$", line)
        if m:
            cur = m.group(2)
            stack.setdefault(cur, 0)
            continue
        if cur is None:
            continue
        m = re.search(r"sub\s+\$0x([0-9a-f]+),%rsp", line)
        if m:
            stack[cur] += int(m.group(1), 16)
        m = re.search(r"call\s+[0-9a-f]+ <(.+)>", line)
        if m:
            target = m.group(1)
            edges[cur].add(target)
            if "panic_bounds_check" in target:
                bounds[cur] += 1
    return stack, edges, bounds


def cmd_stack(elf, budget=None):
    stack, edges, _ = disassemble(elf)
    best = {}
    best_next = {}
    sys.setrecursionlimit(1_000_000)
    visiting = set()

    def dfs(n):
        if n in best:
            return best[n]
        if n in visiting:
            return 0
        visiting.add(n)
        m = 0
        nxt = None
        for t in edges.get(n, ()):
            if t not in stack:
                continue
            v = dfs(t)
            if v > m:
                m, nxt = v, t
        visiting.discard(n)
        best[n] = stack.get(n, 0) + m
        best_next[n] = nxt
        return best[n]

    rows = sorted(((dfs(n), n) for n in stack), reverse=True)
    print("Conservative maximum direct-call stack chain (bytes):")
    for v, n in rows[:30]:
        print(f"{v:8d}  {n[:120]}")
    print("\nLargest single frames:")
    for v, n in sorted(((s, n) for n, s in stack.items()), reverse=True)[:20]:
        print(f"{v:8d}  {n[:120]}")
    if budget is not None:
        worst, name = rows[0]
        if worst > budget:
            print(f"\nSTACK BUDGET FAIL: {worst} B > {budget} B at {name}")
            raise SystemExit(1)
        print(f"\nSTACK BUDGET OK: worst {worst} B <= {budget} B")


def cmd_bounds(elf):
    _, _, bounds = disassemble(elf)
    total = sum(bounds.values())
    print(f"{total} direct call sites to panic_bounds_check in {len(bounds)} functions")
    for n, c in bounds.most_common(30):
        print(f"{c:4d}  {n[:120]}")


def cmd_path(elf, root):
    stack, edges, _ = disassemble(elf)
    best = {}
    best_next = {}
    visiting = set()

    def dfs(n):
        if n in best:
            return best[n]
        if n in visiting:
            return 0
        visiting.add(n)
        m = 0
        nxt = None
        for t in edges.get(n, ()):
            if t not in stack:
                continue
            v = dfs(t)
            if v > m:
                m, nxt = v, t
        visiting.discard(n)
        best[n] = stack.get(n, 0) + m
        best_next[n] = nxt
        return best[n]

    dfs(root)
    print(f"Conservative deepest direct-call path from {root}: {best.get(root, 0)} B")
    n = root
    total = 0
    while n is not None:
        total += stack.get(n, 0)
        print(f"  {stack.get(n, 0):7d} B  cumulative {total:7d}  {n[:110]}")
        n = best_next.get(n)
    print("NOTE: sums every sub rsp in a function, including mutually exclusive branches.")


def main():
    if len(sys.argv) not in (3, 4):
        print(__doc__)
        raise SystemExit(2)
    what, path = sys.argv[1], sys.argv[2]
    if what == "types":
        cmd_types(path)
    elif what == "stack":
        cmd_stack(path, int(sys.argv[3]) if len(sys.argv) == 4 else None)
    elif what == "bounds":
        cmd_bounds(path)
    elif what == "path" and len(sys.argv) == 4:
        cmd_path(path, sys.argv[3])
    else:
        print(__doc__)
        raise SystemExit(2)


if __name__ == "__main__":
    main()
