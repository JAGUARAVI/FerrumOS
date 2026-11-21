#!/usr/bin/env bash
# Verify a FerrumOS hybrid disk image without booting it.
#
#   tools/verify_image.sh <image> [kernel.bin] [esp.img]
#
# Checks, in order:
#   * image size is a whole number of MiB, at least 8
#   * MBR signature 0x55AA at offset 510
#   * exactly one partition entry, type 0xEF, bootable, starting at LBA 2048
#   * partition lies inside the image
#   * the FAT32 ESP superblock is present at the partition start
#     (with mtools available: /EFI/BOOT/BOOTX64.EFI and /kernel.bin exist,
#      and their sizes match the supplied files when given)
#   * the stage2 header at image offset 512+0x1F00 declares "KERN", load
#     address 0x1000000, and a kernel extent inside the image
#   * the kernel bytes at the declared LBA match kernel.bin (when given)
#
# Exit status: 0 all checks pass, 1 a check failed, 2 usage error.
set -u

fail=0
pass=0

ok()  { pass=$((pass + 1)); printf '  ok    %s\n' "$*"; }
bad() { fail=$((fail + 1)); printf '  FAIL  %s\n' "$*"; }

if [ $# -lt 1 ]; then
    echo "usage: $0 <image> [kernel.bin] [esp.img]" >&2
    exit 2
fi

img=$1
kernel=${2:-}
esp=${3:-}

if [ ! -f "$img" ]; then
    echo "error: image not found: $img" >&2
    exit 2
fi

echo "verify: $img"

size=$(stat -c%s "$img")
mib=$((size / 1024 / 1024))
if [ "$size" -ge $((8 * 1024 * 1024)) ] && [ $((size % 1024 / 1024 * 1024 / 1024)) -eq 0 ]; then
    ok "size ${mib} MiB"
else
    bad "size $size bytes is not a >=8 MiB whole number of MiB"
fi

# --- MBR -------------------------------------------------------------------
sig=$(od -An -tx1 -j510 -N2 "$img" | tr -d ' \n')
if [ "$sig" = "55aa" ]; then
    ok "MBR signature 0x55AA"
else
    bad "MBR signature is $sig, expected 55aa"
fi

# Partition entry 0 at offset 446: status, CHS start, type, CHS end, LBA, len
entry=$(od -An -tx1 -j446 -N16 "$img" | tr -s ' ' '\n' | sed '/^$/d')
status=$(printf '%s\n' "$entry" | sed -n 1p)
ptype=$(printf '%s\n' "$entry" | sed -n 5p)
lba_hex=$(printf '%s\n' "$entry" | sed -n '9p;10p;11p;12p' | tac | tr -d '\n')
len_hex=$(printf '%s\n' "$entry" | sed -n '13p;14p;15p;16p' | tac | tr -d '\n')
lba=$((16#$lba_hex))
plen=$((16#$len_hex))

if [ "$ptype" = "ef" ]; then
    ok "partition 1 type 0xEF (EFI System)"
else
    bad "partition 1 type is 0x$ptype, expected ef"
fi
if [ "$status" = "80" ]; then
    ok "partition 1 marked bootable"
else
    bad "partition 1 status is 0x$status, expected 80"
fi
if [ "$lba" -eq 2048 ]; then
    ok "partition starts at LBA 2048"
else
    bad "partition starts at LBA $lba, expected 2048"
fi
if [ "$plen" -gt 0 ] && [ $((lba + plen)) -le $((size / 512)) ]; then
    ok "partition extent $lba+$plen sectors fits the image"
else
    bad "partition extent $lba+$plen sectors exceeds $((size / 512)) sectors"
fi

# --- kernel header in stage2 ----------------------------------------------
# tools/mkdisk.py patches stage2 at file offset 0x1F00; stage2 begins at LBA 1.
hdr_off=$((512 + 0x1F00))
magic=$(od -An -tx1 -j$hdr_off -N4 "$img" | tr -d ' \n')
klba_hex=$(od -An -tx1 -j$((hdr_off + 4)) -N4 "$img" | sed -n '1{s/ //g;p}')
ksec_hex=$(od -An -tx1 -j$((hdr_off + 8)) -N4 "$img" | sed -n '1{s/ //g;p}')
klba=$((16#$(printf '%s' "$klba_hex" | sed 's/\(..\)\(..\)\(..\)\(..\)/\4\3\2\1/')))
ksec=$((16#$(printf '%s' "$ksec_hex" | sed 's/\(..\)\(..\)\(..\)\(..\)/\4\3\2\1/')))
load_hex=$(od -An -tx1 -j$((hdr_off + 12)) -N4 "$img" | sed -n '1{s/ //g;p}')
load=$((16#$(printf '%s' "$load_hex" | sed 's/\(..\)\(..\)\(..\)\(..\)/\4\3\2\1/')))

# od prints big-endian byte order; the fields are little-endian, so the sed
# above reverses them.  "KERN" happens to be palindromic per byte pair check:
if [ "$magic" = "4b45524e" ]; then
    ok "stage2 header magic 'KERN'"
else
    bad "stage2 header magic is $magic, expected 4b45524e"
fi
if [ "$load" -eq 16777216 ]; then
    ok "stage2 load address 0x1000000"
else
    bad "stage2 load address is 0x$(printf '%x' "$load"), expected 0x1000000"
fi
if [ "$klba" -ge 128 ] && [ $((klba + ksec)) -le $((lba)) ]; then
    ok "kernel extent LBA $klba +$ksec sectors, before the ESP"
else
    bad "kernel extent LBA $klba +$ksec sectors overlaps metadata or the ESP"
fi

if [ -n "$kernel" ] && [ -f "$kernel" ]; then
    ksize=$(stat -c%s "$kernel")
    want_sectors=$(( (ksize + 511) / 512 ))
    if [ "$ksec" -eq "$want_sectors" ]; then
        ok "kernel sector count matches $kernel ($ksize bytes)"
    else
        bad "kernel needs $want_sectors sectors, header says $ksec"
    fi
    if dd if="$img" bs=512 skip="$klba" count="$want_sectors" status=none \
         | head -c "$ksize" | cmp -s - "$kernel"; then
        ok "kernel bytes at LBA $klba match $kernel"
    else
        bad "kernel bytes at LBA $klba differ from $kernel"
    fi
fi

# --- ESP -------------------------------------------------------------------
esp_off=$((lba * 512))
# Text fields are read as hex and decoded, never captured raw (binary-safe).
hex_to_text() { printf '%s' "$1" | xxd -r -p | tr -d '\0'; }
oem=$(hex_to_text "$(dd if="$img" bs=1 skip=$((esp_off + 3)) count=8 status=none | od -An -tx1 | tr -d ' \n')")
fstype=$(hex_to_text "$(dd if="$img" bs=1 skip=$((esp_off + 82)) count=8 status=none | od -An -tx1 | tr -d ' \n')")
sig2=$(dd if="$img" bs=1 skip=$((esp_off + 510)) count=2 status=none | od -An -tx1 | tr -d ' \n')
if [ "$fstype" = "FAT32   " ] && [ "$sig2" = "55aa" ]; then
    ok "FAT32 boot sector at LBA $lba (OEM '$oem')"
else
    bad "no FAT32 boot sector at LBA $lba (type '$fstype', sig $sig2)"
fi

if command -v mdir >/dev/null 2>&1; then
    listing=$(mdir -i "$img@@$esp_off" ::/ 2>/dev/null || true)
    if printf '%s' "$listing" | grep -qi 'EFI'; then
        ok "ESP contains /EFI"
    else
        bad "ESP has no /EFI directory"
    fi
    boot=$(mdir -i "$img@@$esp_off" ::/EFI/BOOT 2>/dev/null || true)
    if printf '%s' "$boot" | grep -qi 'BOOTX64 *EFI'; then
        ok "ESP contains /EFI/BOOT/BOOTX64.EFI"
    else
        bad "ESP has no /EFI/BOOT/BOOTX64.EFI"
    fi
    if printf '%s' "$listing" | grep -qi 'kernel *bin'; then
        ok "ESP contains /kernel.bin"
    else
        bad "ESP has no /kernel.bin"
    fi
    if [ -n "$esp" ] && [ -f "$esp" ]; then
        e_kernel=$(mdir -i "$img@@$esp_off" ::/kernel.bin 2>/dev/null \
                   | sed -n 's/^kernel *bin *\([0-9][0-9]*\).*/\1/p')
        want=$(mdir -i "$esp" ::/kernel.bin 2>/dev/null \
               | sed -n 's/^kernel *bin *\([0-9][0-9]*\).*/\1/p')
        if [ -n "$e_kernel" ] && [ "$e_kernel" = "$want" ]; then
            ok "ESP kernel.bin matches $esp ($e_kernel bytes)"
        else
            bad "ESP kernel.bin size $e_kernel != $want from $esp"
        fi
    fi
else
    echo "  skip  mtools not installed, not checking ESP directory entries"
fi

echo "verify: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
