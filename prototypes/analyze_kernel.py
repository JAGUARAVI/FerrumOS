#!/usr/bin/env python3
"""Reproduce the kernel layout/stack/bounds-check numbers in REPORT.md.

Usage:
  python3 prototypes/analyze_kernel.py types  PATH_TO_print-type-sizes.txt
  python3 prototypes/analyze_kernel.py stack  PATH_TO_kernel.elf [BUDGET_BYTES]
  python3 prototypes/analyze_kernel.py gate   PATH_TO_kernel.elf [BUDGET_BYTES]
  python3 prototypes/analyze_kernel.py bounds PATH_TO_kernel.elf
  python3 prototypes/analyze_kernel.py path   PATH_TO_kernel.elf FUNCTION

`gate` is the CI form: it evaluates only call chains rooted at task entry
points (shell, netd, kernel workers, the native/Linux syscall dispatchers and
the interrupt dispatcher) and exits 1 when the conservative sum exceeds the
budget.  Boot-only roots (`_start`, `kernel_main`) are deliberately excluded
because the linker gives them a 512 KiB boot stack; their numbers are still
printed by the plain `stack` mode.  The estimator is conservative in one
direction (it sums every `sub rsp` in a function, including mutually exclusive
branches) and not conservative in another (indirect calls, tail calls and IRQ
nesting on top of a syscall are not modelled), which is why the gate budget is
below the 64 KiB slot and the runtime meter in `kernel/src/kstack.rs` exists.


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


# Kernel-task entry points.  These run on a 64 KiB slot (60 KiB usable above
# the guard page).  Boot-only roots are intentionally absent.
TASK_ROOTS = (
    "dispatch_native_frame",
    "linux_syscall_dispatch",
    "interrupt_dispatch",
    "5shell3run",
    "9netd_main",
    "11stress_task",
    "13stress_worker",
    "10ctx_worker",
    "12bench_worker",
    "9pump_task",
)


def _chains(stack, edges):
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

    for n in stack:
        dfs(n)
    return best, best_next


def cmd_gate(elf, budget=48 * 1024):
    stack, edges, _ = disassemble(elf)
    best, best_next = _chains(stack, edges)
    roots = []
    missing = []
    for pat in TASK_ROOTS:
        hits = [n for n in stack if pat in n]
        if not hits:
            missing.append(pat)
        for h in hits:
            if h not in roots:
                roots.append(h)
    if missing:
        for pat in missing:
            print(f"STACK-GATE FAIL: task root not found: {pat}")
        raise SystemExit(1)
    roots.sort(key=lambda n: best[n], reverse=True)
    print("Task-stack roots (conservative direct-call sum):")
    for n in roots:
        print(f"  {best[n]:8d} B  {n[:110]}")
    worst_root = roots[0]
    worst = best[worst_root]
    print(f"\nWorst task chain: {worst} B at {worst_root}")
    n = worst_root
    total = 0
    while n is not None:
        total += stack.get(n, 0)
        print(f"  {stack.get(n, 0):7d} B  cumulative {total:7d}  {n[:110]}")
        n = best_next.get(n)
    # Warn before the hard fail so a growing chain is visible in CI logs
    # while it still fits.  The hard budget is 48 KiB (80% of the 60 KiB
    # usable stack); the runtime meter is the measured evidence.
    warn = budget * 5 // 6
    if worst > warn:
        print(f"STACK-GATE WARN: {worst} B > {warn} B warning threshold")
    if worst > budget:
        print(f"STACK-GATE FAIL: {worst} B > {budget} B task-stack budget")
        raise SystemExit(1)
    print(
        f"STACK-GATE OK: worst task chain {worst} B <= {budget} B "
        f"(usable stack 61440 B, guard page 4096 B)"
    )
    print(
        "NOTE: sums every sub rsp (over-counts exclusive branches); does not "
        "model indirect calls/tail calls/IRQ nesting. The runtime meter "
        "(kernel/src/kstack.rs) is the measured counterpart."
    )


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
    elif what == "gate":
        cmd_gate(path, int(sys.argv[3]) if len(sys.argv) == 4 else 60 * 1024)
    elif what == "bounds":
        cmd_bounds(path)
    elif what == "path" and len(sys.argv) == 4:
        cmd_path(path, sys.argv[3])
    else:
        print(__doc__)
        raise SystemExit(2)


if __name__ == "__main__":
    main()
