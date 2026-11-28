#!/usr/bin/env python3
"""Render the FerrumOS README performance charts from committed measurements.

The input is docs/media/perf/perf-data.csv.  Every row names the owning
section of docs/PERFORMANCE.md and the raw result directory it came from.
This script does not measure anything and does not smooth or extrapolate: it
draws the numbers in the CSV, with the test-machine caveat on every chart.

Usage:
  python3 tools/perf_chart.py                 # write docs/media/perf/*.svg
  python3 tools/perf_chart.py --check         # fail if a chart is stale
"""
from __future__ import annotations

import argparse
import csv
import math
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DATA = os.path.join(ROOT, "docs", "media", "perf", "perf-data.csv")
OUT = os.path.join(ROOT, "docs", "media", "perf")

BG = "#ffffff"
INK = "#1f2328"
MUTED = "#57606a"
GRID = "#d0d7de"
BLUE = "#4f7cff"
ORANGE = "#e07b39"
GREY = "#8c959f"
GREEN = "#2da44e"

FONT = "font-family='-apple-system,BlinkMacSystemFont,Segoe UI,Noto Sans,DejaVu Sans,sans-serif'"


def esc(s: str) -> str:
    return (s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
             .replace('"', "&quot;"))


def load() -> list[dict[str, str]]:
    with open(DATA, newline="") as f:
        return list(csv.DictReader(f))


def svg_open(w: int, h: int, title: str, subtitle: str) -> list[str]:
    return [
        f"<svg xmlns='http://www.w3.org/2000/svg' width='{w}' height='{h}' "
        f"viewBox='0 0 {w} {h}' role='img' aria-label='{esc(title)}'>",
        f"<rect width='{w}' height='{h}' fill='{BG}'/>",
        f"<text x='28' y='34' {FONT} font-size='20' font-weight='700' fill='{INK}'>{esc(title)}</text>",
        f"<text x='28' y='56' {FONT} font-size='13' fill='{MUTED}'>{esc(subtitle)}</text>",
    ]


def svg_close(w: int, h: int) -> list[str]:
    return [
        f"<text x='28' y='{h - 24}' {FONT} font-size='10.5' fill='{MUTED}'>"
        "QEMU TCG, one guest vCPU; guest TSC cycles compare within one boot "
        "- not a physical-hardware or wall-clock claim.</text>",
        f"<text x='28' y='{h - 9}' {FONT} font-size='10.5' fill='{MUTED}'>"
        "Raw data: docs/media/perf/perf-data.csv. Every row cites docs/PERFORMANCE.md "
        "and its tests/perf/results source.</text>",
        "</svg>",
    ]


def legend(x: int, y: int, items: list[tuple[str, str]]) -> list[str]:
    out = []
    cx = x
    for label, color in items:
        out.append(f"<rect x='{cx}' y='{y - 9}' width='11' height='11' rx='2' fill='{color}'/>")
        out.append(f"<text x='{cx + 16}' y='{y}' {FONT} font-size='12' fill='{INK}'>{esc(label)}</text>")
        cx += 22 + int(len(label) * 6.6)
    return out


def grouped_chart(rows, title, subtitle, groups, series, colors, log=False,
                  unit="cycles/op", width=900, height=420) -> str:
    """Vertical grouped bars. values are looked up by (group, series)."""
    vals: dict[tuple[str, str], float] = {}
    for r in rows:
        vals[(r["group"], r["series"])] = float(r["value"])
    out = svg_open(width, height, title, subtitle)
    left, right, top, bottom = 74, 30, 94, 96
    pw, ph = width - left - right, height - top - bottom
    out += legend(left, 80, list(zip(series, colors)))
    if log:
        allv = [v for v in vals.values() if v > 0]
        lo, hi = math.log10(min(allv) * 0.8), math.log10(max(allv) * 1.3)
        def y_of(v: float) -> float:
            return top + ph - (math.log10(v) - lo) / (hi - lo) * ph
        ticks = [t for t in (1, 2, 5, 10, 20, 50, 100, 200, 500, 1000, 2000, 5000,
                             10000, 20000, 50000, 100000, 1000000, 10000000) if 10 ** lo <= t <= 10 ** hi]
    else:
        hi = max(vals.values()) * 1.18
        def y_of(v: float) -> float:
            return top + ph - v / hi * ph
        step = 2000
        ticks = list(range(0, int(hi) + step, step))
    for t in ticks:
        y = y_of(t)
        out.append(f"<line x1='{left}' y1='{y:.1f}' x2='{left + pw}' y2='{y:.1f}' stroke='{GRID}' stroke-width='1'/>")
        label = f"{t / 1000:g}k" if t >= 1000 else f"{t:g}"
        out.append(f"<text x='{left - 8}' y='{y + 4:.1f}' text-anchor='end' {FONT} font-size='11' fill='{MUTED}'>{label}</text>")
    gw = pw / len(groups)
    bw = min(52, gw / (len(series) + 1.2))
    for gi, g in enumerate(groups):
        gx = left + gi * gw
        for si, s in enumerate(series):
            v = vals.get((g, s), 0.0)
            if v <= 0:
                continue
            y = y_of(v)
            x = gx + gw / 2 - (len(series) * bw) / 2 + si * bw
            out.append(f"<rect x='{x:.1f}' y='{y:.1f}' width='{bw - 3:.1f}' height='{top + ph - y:.1f}' rx='3' fill='{colors[si]}'/>")
            shown = f"{v:,.1f}" if v < 100 else f"{v:,.0f}"
            out.append(f"<text x='{x + (bw - 3) / 2:.1f}' y='{y - 5:.1f}' text-anchor='middle' {FONT} font-size='10.5' fill='{MUTED}'>{shown}</text>")
        out.append(f"<text x='{gx + gw / 2:.1f}' y='{top + ph + 20:.1f}' text-anchor='middle' {FONT} font-size='12' fill='{INK}'>{esc(g)}</text>")
    out.append(f"<text transform='translate(20 {top + ph / 2}) rotate(-90)' text-anchor='middle' {FONT} font-size='11' fill='{MUTED}'>{esc(unit)}</text>")
    out += svg_close(width, height)
    return "\n".join(out)


def pipe_chart(rows) -> str:
    vals = {(r["group"], r["series"]): float(r["value"]) for r in rows}
    width, height = 900, 400
    out = svg_open(width, height, "Pipe wait queue vs 2 ms polling",
                   "Same workload and fixture, interleaved inside one boot; lower latency and higher throughput are better")
    panels = [
        ("1-byte ping-pong", "microseconds / round trip", "1-byte ping-pong (us, lower is better)", 1.0),
        ("4 MiB stream", "MiB/s", "4 MiB stream (MiB/s, higher is better)", 1.0),
    ]
    pw = 360
    for pi, (group, unit, ptitle, _) in enumerate(panels):
        x0 = 60 + pi * 440
        top, ph = 130, 190
        base = vals[(group, "legacy 2 ms poll")]
        fast = vals[(group, "wait queue")]
        hi = max(base, fast) * 1.15
        for i, (label, v, color) in enumerate((("legacy 2 ms poll", base, ORANGE),
                                               ("wait queue", fast, BLUE))):
            bh = v / hi * ph
            x = x0 + 50 + i * 130
            out.append(f"<rect x='{x}' y='{top + ph - bh:.1f}' width='86' height='{bh:.1f}' rx='4' fill='{color}'/>")
            out.append(f"<text x='{x + 43}' y='{top + ph - bh - 8:.1f}' text-anchor='middle' {FONT} font-size='13' font-weight='700' fill='{INK}'>{v:g}</text>")
            out.append(f"<text x='{x + 43}' y='{top + ph + 18}' text-anchor='middle' {FONT} font-size='11.5' fill='{MUTED}'>{esc(label)}</text>")
        out.append(f"<line x1='{x0 + 20}' y1='{top + ph}' x2='{x0 + 350}' y2='{top + ph}' stroke='{GRID}'/>")
        out.append(f"<text x='{x0 + 190}' y='{top - 16}' text-anchor='middle' {FONT} font-size='14' font-weight='700' fill='{INK}'>{esc(ptitle)}</text>")
        out.append(f"<text x='{x0 + 190}' y='{top + ph + 40}' text-anchor='middle' {FONT} font-size='11' fill='{MUTED}'>{esc(unit)}</text>")
        speed = base / fast if "ping" in group else fast / base
        out.append(f"<text x='{x0 + 190}' y='{top + ph + 62}' text-anchor='middle' {FONT} font-size='12' fill='{GREEN}'>{speed:.1f}x better</text>")
    out += svg_close(width, height)
    return "\n".join(out)


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--check", action="store_true")
    a = ap.parse_args()
    rows = load()
    by = lambda c: [r for r in rows if r["chart"] == c]
    charts = {
        "perf-abi-entry.svg": grouped_chart(
            by("abi_entry"), "Native ABI v2 vs Linux ABI in the same boot",
            "Guest TSC cycles per call; lower is better. Linux/native ratio is printed in docs/PERFORMANCE.md §3.3.",
            ["getpid", "getppid", "clock_gettime"], ["native v2", "Linux"], [BLUE, ORANGE]),
        "perf-vdso.svg": grouped_chart(
            by("vdso"), "The native vDSO page vs a trapped syscall",
            "Getpid is a read-only page; clock_gettime is a v3 conversion. Log scale.",
            ["getpid", "clock_gettime"], ["native vDSO", "Linux syscall", "trapped syscall"],
            [BLUE, ORANGE, GREY], log=True),
        "perf-ffs2.svg": grouped_chart(
            by("ffs2"), "FerrumFS2 write path: baseline vs batched COW commit",
            "One write per op; lower is better. w1/w2k/w64k are Linux writes, nw64k is a native write. Log scale.",
            ["w1", "w2k", "w64k", "nw64k"], ["baseline", "write-batch"], [ORANGE, BLUE],
            log=True, unit="million guest TSC cycles/op"),
        "perf-pipe.svg": pipe_chart(by("pipe")),
    }
    os.makedirs(OUT, exist_ok=True)
    stale = []
    for name, body in charts.items():
        path = os.path.join(OUT, name)
        if a.check:
            old = open(path).read() if os.path.exists(path) else ""
            if old != body + "\n":
                stale.append(name)
        else:
            with open(path, "w") as f:
                f.write(body + "\n")
            print(f"wrote {os.path.relpath(path, ROOT)}")
    if stale:
        print("perf_chart: stale charts: " + ", ".join(stale), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
