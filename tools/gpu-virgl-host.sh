#!/usr/bin/env bash
# Reversible host setup for the FerrumOS QEMU virgl gates.
#
# The gates run QEMU with `-display egl-headless -device virtio-gpu-gl-pci`;
# QEMU needs an EGL/DRM render node even when the host has no physical GPU.
# On such a host the `vgem` kernel module provides /dev/dri/renderD128 and
# QEMU can open it once the node is group/other accessible.  This script
# changes only that state and records what it changed:
#
#   tools/gpu-virgl-host.sh status    show the current facts (default)
#   tools/gpu-virgl-host.sh enable    modprobe vgem if needed, chmod 666 nodes
#   tools/gpu-virgl-host.sh disable   restore recorded modes, unload vgem if
#                                     this script loaded it and it is unused
#
# It never edits the repository, /etc or module configuration.  `sudo` is
# used only for modprobe/chmod when not already root.  The state file lives at
# ${XDG_STATE_HOME:-$HOME/.local/state}/ferrum/gpu-virgl-host.
set -euo pipefail

ROOT=$(cd "$(dirname "$0")/.." && pwd)
STATE_DIR=${XDG_STATE_HOME:-${HOME:-/tmp}/.local/state}/ferrum
STATE=$STATE_DIR/gpu-virgl-host
SUDO=
if [ "$(id -u)" -ne 0 ]; then
    if command -v sudo >/dev/null 2>&1 && sudo -n true 2>/dev/null; then
        SUDO=sudo
    else
        echo "gpu-virgl-host: need root or passwordless sudo" >&2
        exit 2
    fi
fi

nodes() {
    ls /dev/dri/renderD* 2>/dev/null || true
}

vgem_loaded() {
    [ -d /sys/module/vgem ]
}

run_qemu_probe() {
    python3 - "$ROOT" <<'PY'
import sys
sys.path.insert(0, sys.argv[1] + "/tests/gpu")
import virgl_host
caps = virgl_host.probe(use_cache=False)
print("  " + caps.summary())
print("  reason: " + (caps.reason or "none"))
raise SystemExit(0 if caps.ok else 1)
PY
}

status() {
    echo "gpu-virgl-host: status"
    echo "  qemu: $(command -v qemu-system-x86_64 || echo missing)"
    echo "  vgem loaded: $(vgem_loaded && echo yes || echo no)"
    local found=0
    for n in $(nodes); do
        found=1
        echo "  node: $(stat -c '%n mode=%a owner=%U:%G' "$n")"
    done
    [ "$found" = 1 ] || echo "  node: none"
    if [ -f "$STATE" ]; then
        echo "  recorded state: $(tr '\n' ' ' < "$STATE")"
    fi
    echo "  qemu virgl probe:"
    run_qemu_probe || true
}

enable() {
    mkdir -p "$STATE_DIR"
    if ! vgem_loaded; then
        $SUDO modprobe vgem
        echo "loaded=1" >> "$STATE"
        echo "gpu-virgl-host: loaded vgem"
    fi
    # Wait for udev to create the render node.
    for _ in $(seq 1 50); do
        [ -n "$(nodes)" ] && break
        sleep 0.1
    done
    local any=0
    for n in $(nodes); do
        any=1
        if [ ! -f "$STATE" ] || ! grep -q "^mode:$n:" "$STATE"; then
            echo "mode:$n:$(stat -c %a "$n")" >> "$STATE"
        fi
        $SUDO chmod 666 "$n"
        echo "gpu-virgl-host: chmod 666 $n"
    done
    if [ "$any" = 0 ]; then
        echo "gpu-virgl-host: vgem is loaded but no render node appeared" >&2
        exit 1
    fi
    status
}

disable() {
    if [ -f "$STATE" ]; then
        while IFS= read -r line; do
            case "$line" in
                mode:*)
                    rest=${line#mode:}
                    node=${rest%:*}
                    mode=${rest##*:}
                    if [ -e "$node" ]; then
                        $SUDO chmod "$mode" "$node"
                        echo "gpu-virgl-host: restored $node mode $mode"
                    fi
                    ;;
            esac
        done < "$STATE"
        if grep -q '^loaded=1$' "$STATE" && vgem_loaded; then
            if [ -z "$(ls -A /sys/module/vgem/holders 2>/dev/null)" ]; then
                $SUDO modprobe -r vgem && echo "gpu-virgl-host: unloaded vgem"
            else
                echo "gpu-virgl-host: vgem still referenced; left loaded"
            fi
        fi
        rm -f "$STATE"
    else
        echo "gpu-virgl-host: no recorded state; nothing to restore"
    fi
}

case "${1:-status}" in
    status) status ;;
    enable) enable ;;
    disable) disable ;;
    *)
        echo "usage: $0 [status|enable|disable]" >&2
        exit 2
        ;;
esac
