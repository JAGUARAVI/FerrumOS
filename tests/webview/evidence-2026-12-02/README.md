# Native webview M1 evidence (2026-12-02)

Command: `TEST_TMPDIR=/tmp/opencode/webview make test-webview`

Environment: BIOS, q35, `virtio-gpu-pci` (1280x800 scanout),
`virtio-tablet-pci`, TCG (no `/dev/kvm`), QMP screendumps.  The webview is a
960x640 native xdg_toplevel at (16,48), app id `ferrum.webview`.

| File | State | SHA-256 |
|---|---|---|
| `webview-index.png` | `file:///disk/webview/index.html`: blue hero, RGB blocks, controls, native->JS state, links | `9307b57eaeea88d1537e417368a07cf19571de655921efd71d03941ac036d849` |
| `webview-bridge.png` | after the JS bridge button: green state block/repaint, page DOM updated | `c7a9a177ef5adf8730e3703f5ed1b37b88b45b83d2f6d3d6f195baf8ba5d601f` |
| `webview-http.png` | local HTTP fixture `http://10.0.2.2:<port>/`, status 200 | `3f71badd46fe00f1e3f034a7e8a791f2fd43933077bc3ceefadd7f99c4d8061a` |
| `webview-next.png` | second local file after a real anchor click | `e503ece7a59c99a900668ff84a768f5d311d3a04c24ff43803cbd46df8df478c` |
| `webview-error.png` | missing-file error page | `8983b827b9d04dfe73a38a359626815a3d2658bf1c0b9be617f4f991de37b158` |
| `webview-scroll-after.png` | after `wl_pointer` wheel scrolling | `f1f3eb250667dd50034c91fb72bec3c6eb5ee746818b5880e0a69ad36397137b` |
| `webview-max.png` | F11 xdg configure/ack maximize to 1280x800 | `73af695a7d5feadb8a4a80dc49e87fc8b2d031af3f616e8d7c2aa2b47694d6f9` |

The test also asserts serial markers for typing, Ctrl+A/C/V through the kernel
text clipboard, `/bin/clipread` reading the copied bytes after the view exits,
both JS bridge directions, navigation/back, and exit status 0.  These are QMP
pixels from the real guest scanout, not synthetic images.  No GPU, Firefox,
WebKit, GTK or physical-hardware claim is made.
