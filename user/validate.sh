#!/usr/bin/env bash
# Validate one FerrumOS native ELF.
#
#   validate.sh [--mode static|pie|dso|interp] <elf>
#
# static  (default) historical freestanding ET_EXEC at 0x10000400000:
#         no PT_INTERP/DYNAMIC/NEEDED, no undefined symbols, W^X, entry in
#         the first executable LOAD, <= 1 MiB.
# pie     native static-PIE: ET_DYN linked at 0, no PT_INTERP, only
#         R_X86_64_RELATIVE relocations (the kernel applies exactly those),
#         ELF header inside the first LOAD so AT_PHDR is valid.
# interp  native dynamically linked executable: ET_DYN linked at 0,
#         PT_INTERP exactly /bin/ld-ferrum, DT_NEEDED present, a SysV
#         DT_HASH, relocations limited to the set /bin/ld-ferrum implements.
# dso     native shared object: ET_DYN linked at 0, no PT_INTERP, DT_SONAME,
#         DT_HASH, no TLS segment (this milestone's loader rejects it), and
#         the same relocation allowlist.
#
# Every mode also enforces: x86-64 little endian, no W+X LOAD, page-aligned
# segment boundaries, no TEXTREL, SYSV hash (the loader does not parse GNU
# hash), and a bounded file size.
set -euo pipefail

mode="static"
if [ "${1:-}" = "--mode" ]; then
    mode="${2:?usage: validate.sh [--mode static|pie|dso|interp] <elf>}"
    shift 2
fi
elf="${1:?usage: validate.sh [--mode static|pie|dso|interp] <elf>}"
case "$mode" in
    static|pie|dso|interp) ;;
    *) echo "validate: unknown mode $mode" >&2; exit 2 ;;
esac
if [ ! -f "$elf" ]; then
    echo "validate: missing $elf" >&2
    exit 2
fi

max_size="${FERRUM_MAX_ELF_SIZE:-$((1024 * 1024))}"
size=$(stat -c%s "$elf")
if [ "$size" -gt "$max_size" ]; then
    echo "    ! size $size exceeds the configured limit $max_size"
    echo "    ! VALIDATION FAILED: $elf" >&2
    exit 1
fi

python3 - "$mode" "$elf" <<'PY'
import re
import subprocess
import sys

mode, elf = sys.argv[1], sys.argv[2]
errors = []


def run(*args):
    return subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                          text=True, check=False).stdout


hdr = run("readelf", "-hW", elf)
if "Class:" not in hdr or "ELF64" not in hdr:
    errors.append("not ELF64")
if re.search(r"Data:.*little endian", hdr) is None:
    errors.append("not little endian")
m = re.search(r"Type:\s+(\S+)", hdr)
etype = m.group(1) if m else "?"
if "X86-64" not in hdr:
    errors.append("not x86-64")
m = re.search(r"Entry point address:\s+(\S+)", hdr)
entry = int(m.group(1), 0) if m else 0
want_type = "EXEC" if mode == "static" else "DYN"
if etype != want_type:
    errors.append(f"type {etype}, expected {want_type}")

ph = run("readelf", "-lW", elf)
loads = []
interp = None
tls_memsz = 0
dynamic_phdr = False
for line in ph.splitlines():
    t = line.split()
    if not t:
        continue
    if t[0] == "INTERP":
        interp = ""
    if t[0] == "DYNAMIC":
        dynamic_phdr = True
    if t[0] == "TLS":
        # Offset VirtAddr PhysAddr FileSiz MemSiz Flg Align
        tls_memsz = int(t[5], 0)
    if t[0] != "LOAD":
        continue
    if len(t) < 8:
        continue
    off, vaddr, _paddr, filesz, memsz, align = t[1], t[2], t[3], t[4], t[5], t[-1]
    flags = "".join(t[6:-1])
    loads.append((int(off, 0), int(vaddr, 0), int(filesz, 0), int(memsz, 0),
                  flags, int(align, 0)))
if "[Requesting program interpreter:" in ph:
    mm = re.search(r"\[Requesting program interpreter:\s*([^\]]+)\]", ph)
    interp = mm.group(1).strip() if mm else ""

if not loads:
    errors.append("no LOAD segment")
if len(loads) > 4:
    errors.append(f"too many LOAD segments: {len(loads)}")
USER_BASE = 0x10000000000
IMAGE = USER_BASE + 4 * 1024 * 1024
WINDOW = 64 * 1024 * 1024
for i, (off, va, filesz, memsz, flags, align) in enumerate(loads):
    if filesz > memsz:
        errors.append(f"LOAD {i}: p_filesz > p_memsz")
    if "W" in flags and "E" in flags:
        errors.append(f"LOAD {i}: W+X at {va:#x}")
    if align not in (0, 1) and (align & (align - 1) != 0 or align < 0x1000):
        errors.append(f"LOAD {i}: bad align {align:#x}")
    if align not in (0, 1) and (va % align) != (off % align):
        errors.append(f"LOAD {i}: vaddr/offset alignment mismatch")
    if va % 0x1000 or off % 0x1000:
        # /bin/ld-ferrum maps one page per segment, so every native
        # producer (static, PIE or shared object) keeps both page aligned.
        errors.append(f"LOAD {i}: not page aligned (vaddr={va:#x} off={off:#x})")
    if mode == "static":
        if va < IMAGE or va + memsz > IMAGE + 16 * 1024 * 1024:
            errors.append(f"LOAD {i}: outside the static image window")
    else:
        if va + memsz > 16 * 1024 * 1024:
            errors.append(f"LOAD {i}: link-time image above 16 MiB")
        if i == 0 and va != 0:
            errors.append(f"first LOAD vaddr {va:#x}, expected 0")
if loads and not any(va <= entry < va + memsz and "E" in fl
                     for _o, va, _f, memsz, fl, _a in loads):
    errors.append(f"entry {entry:#x} is not inside an executable LOAD")

if mode == "static":
    if entry != IMAGE:
        errors.append(f"entry {entry:#x}, expected {IMAGE:#x}")
    if interp is not None:
        errors.append("unexpected PT_INTERP")
    if dynamic_phdr:
        errors.append("unexpected PT_DYNAMIC")
else:
    if mode == "pie":
        if interp is not None:
            errors.append("static-PIE must not have PT_INTERP")
    elif mode == "interp":
        if interp != "/bin/ld-ferrum":
            errors.append(f"PT_INTERP {interp!r}, expected '/bin/ld-ferrum'")
    else:
        if interp is not None:
            errors.append("shared object must not have PT_INTERP")
    if not dynamic_phdr:
        errors.append("missing PT_DYNAMIC")
    if interp is None and mode != "dso":
        # static-PIE: ELF header must be inside the first LOAD for AT_PHDR.
        if loads and not (loads[0][0] == 0 and loads[0][2] >= int(
                re.search(r"Start of program headers:\s+(\d+)", hdr).group(1))):
            errors.append("ELF headers are not mapped in the first LOAD")
    if mode == "dso" and tls_memsz != 0:
        errors.append(f"shared object has a TLS segment ({tls_memsz} bytes); "
                      "the native loader does not support DSO TLS yet")

dyn = run("readelf", "-dW", elf)
if "TEXTREL" in dyn:
    errors.append("DF_TEXTREL/text relocations are not supported")
has_hash = "(HASH)" in dyn
has_needed = "(NEEDED)" in dyn
has_soname = "(SONAME)" in dyn
if mode in ("pie", "dso", "interp"):
    if "DYNAMIC" not in dyn and dynamic_phdr is False:
        errors.append("no dynamic section")
    if mode in ("dso", "interp") and not has_hash:
        errors.append("missing SysV DT_HASH (build with --hash-style=both)")
    if mode == "dso" and not has_soname:
        errors.append("missing DT_SONAME")
    if mode == "interp" and not has_needed:
        errors.append("dynamically linked executable has no DT_NEEDED")
    if mode == "pie" and has_needed:
        errors.append("static-PIE has DT_NEEDED")

allowed = {
    "static": set(),
    "pie": {"R_X86_64_NONE", "R_X86_64_RELATIVE"},
    "dso": {"R_X86_64_NONE", "R_X86_64_RELATIVE", "R_X86_64_64",
            "R_X86_64_GLOB_DAT", "R_X86_64_JUMP_SLOT"},
    "interp": {"R_X86_64_NONE", "R_X86_64_RELATIVE", "R_X86_64_64",
               "R_X86_64_GLOB_DAT", "R_X86_64_JUMP_SLOT"},
}[mode]
rel = run("readelf", "-rW", elf)
seen = set()
for line in rel.splitlines():
    t = line.split()
    if not t:
        continue
    for tok in t:
        if tok.startswith("R_X86_64_"):
            seen.add(tok)
for tok in sorted(seen):
    if tok not in allowed:
        errors.append(f"unsupported relocation {tok} for mode {mode}")

syms = run("readelf", "-sW", elf)
undef = sorted({line.split()[-1] for line in syms.splitlines()
                if " UND " in line and line.split() and not line.startswith("Symbol")})
undef = [u for u in undef if u and u != "UND"]
if mode in ("static", "pie") and undef:
    errors.append("undefined symbols: " + ", ".join(undef[:8]))

if errors:
    for e in errors:
        print(f"    ! {e}")
    print(f"    ! VALIDATION FAILED ({mode}): {elf}", file=sys.stderr)
    sys.exit(1)
print(f"    ok {mode} {elf.rsplit('/', 1)[-1]} "
      f"({len(loads)} LOAD, entry {entry:#x})")
PY
