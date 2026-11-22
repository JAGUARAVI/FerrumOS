#!/usr/bin/env bash
# Verify a FerrumOS hybrid disk image without booting it.
#
#   tools/verify_image.sh <image> [kernel.bin] [esp.img]
#
# Checks:
#   * image size is a whole number of MiB, at least 8
#   * MBR signature 0x55AA at offset 510
#   * exactly one bootable ESP (type 0xEF) and optionally one data
#     partition (type 0x99, FerrumFS2 or FerrumFS1) with in-image
#     non-overlapping extents and a recognised superblock magic
#   * the FAT32 ESP superblock at the discovered ESP LBA
#     (with mtools: /EFI/BOOT/BOOTX64.EFI and /kernel.bin, sizes match)
#   * the stage2 header declares "KERN", load address 0x1000000, and a
#     kernel extent that fits and does not overlap ESP/FerrumFS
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
total_sectors=$((size / 512))
if [ "$size" -ge $((8 * 1024 * 1024)) ] && [ $((size % (1024 * 1024))) -eq 0 ]; then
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

# Decode all four primary entries once.  mkdisk/fix_layout may place the
# ESP at 2048 or a later 1 MiB boundary, and FerrumFS after it.
parts=$(python3 - "$img" <<'PY'
import struct, sys
with open(sys.argv[1], "rb") as f:
    f.seek(446)
    table = f.read(64)
for i in range(4):
    e = table[i * 16:(i + 1) * 16]
    ty, status = e[4], e[0]
    lba, length = struct.unpack_from("<II", e, 8)
    if ty == 0 and lba == 0 and length == 0:
        continue
    print(f"{i + 1} {status:02x} {ty:02x} {lba} {length}")
PY
)
esp_count=0
fs_count=0
esp_status=""
esp_lba=0
esp_len=0
fs_lba=0
fs_len=0
while read -r idx status ptype plba plen; do
    [ -z "${idx:-}" ] && continue
    if [ "$ptype" = "ef" ]; then
        esp_count=$((esp_count + 1))
        esp_status=$status
        esp_lba=$plba
        esp_len=$plen
    elif [ "$ptype" = "99" ]; then
        fs_count=$((fs_count + 1))
        fs_lba=$plba
        fs_len=$plen
    elif [ "$plba" -ne 0 ] || [ "$plen" -ne 0 ]; then
        bad "unexpected partition $idx type 0x$ptype at LBA $plba"
    fi
    if [ "$plba" -ne 0 ] && [ "$plen" -gt 0 ]; then
        if [ $((plba + plen)) -le "$total_sectors" ]; then
            ok "partition $idx (0x$ptype) LBA $plba +$plen fits"
        else
            bad "partition $idx LBA $plba +$plen exceeds $total_sectors sectors"
        fi
    fi
done <<< "$parts"

if [ "$esp_count" -eq 1 ]; then
    ok "one EFI System Partition at LBA $esp_lba"
else
    bad "found $esp_count ESP partitions, expected exactly one"
fi
if [ "$esp_status" = "80" ]; then
    ok "ESP marked bootable"
else
    bad "ESP status is 0x$esp_status, expected 80"
fi
if [ "$esp_lba" -gt 0 ] && [ "$esp_len" -gt 0 ] \
   && [ $((esp_lba + esp_len)) -le "$total_sectors" ]; then
    ok "ESP extent $esp_lba +$esp_len fits the image"
else
    bad "ESP extent is invalid"
fi
if [ "$fs_count" -gt 1 ]; then
    bad "found $fs_count FerrumFS partitions, expected at most one"
elif [ "$fs_count" -eq 1 ]; then
    if [ "$esp_lba" -lt $((fs_lba + fs_len)) ] \
       && [ $((esp_lba + esp_len)) -gt "$fs_lba" ]; then
        bad "ESP overlaps FerrumFS at LBA $fs_lba"
    else
        ok "FerrumFS at LBA $fs_lba +$fs_len does not overlap the ESP"
    fi
    fs_magic=$(od -An -tx1 -j$((fs_lba * 512)) -N8 "$img" | tr -d ' \n')
    case "$fs_magic" in
        464653320d0a0000) ok "FerrumFS2 superblock magic at LBA $fs_lba" ;;
        4645525246533031) ok "FerrumFS1 superblock magic at LBA $fs_lba" ;;
        *) bad "data partition magic is $fs_magic, expected FFS2/FerrumFS1" ;;
    esac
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
kend=$((klba + ksec))
if [ "$klba" -ge 128 ] && [ "$ksec" -gt 0 ] && [ "$kend" -le "$total_sectors" ]; then
    ok "kernel extent LBA $klba +$ksec sectors fits"
else
    bad "kernel extent LBA $klba +$ksec is invalid"
fi
if [ "$esp_lba" -gt 0 ] \
   && [ "$klba" -lt $((esp_lba + esp_len)) ] && [ "$kend" -gt "$esp_lba" ]; then
    bad "kernel overlaps the ESP"
else
    ok "kernel does not overlap the ESP"
fi
if [ "$fs_count" -eq 1 ] \
   && [ "$klba" -lt $((fs_lba + fs_len)) ] && [ "$kend" -gt "$fs_lba" ]; then
    bad "kernel overlaps FerrumFS"
else
    ok "kernel does not overlap FerrumFS"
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
if [ "$esp_lba" -gt 0 ] && [ "$esp_len" -gt 0 ]; then
    esp_off=$((esp_lba * 512))
    hex_to_text() { printf '%s' "$1" | xxd -r -p | tr -d '\0'; }
    oem=$(hex_to_text "$(dd if="$img" bs=1 skip=$((esp_off + 3)) count=8 status=none | od -An -tx1 | tr -d ' \n')")
    fstype=$(hex_to_text "$(dd if="$img" bs=1 skip=$((esp_off + 82)) count=8 status=none | od -An -tx1 | tr -d ' \n')")
    sig2=$(dd if="$img" bs=1 skip=$((esp_off + 510)) count=2 status=none | od -An -tx1 | tr -d ' \n')
    if [ "$fstype" = "FAT32   " ] && [ "$sig2" = "55aa" ]; then
        ok "FAT32 boot sector at LBA $esp_lba (OEM '$oem')"
    else
        bad "no FAT32 boot sector at LBA $esp_lba (type '$fstype', sig $sig2)"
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
fi

echo "verify: $pass passed, $fail failed"
[ "$fail" -eq 0 ]
