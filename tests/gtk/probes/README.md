# Historical GTK bring-up probes

These are small, host-buildable diagnostics used while bringing up GTK.  They
are **not** part of `make test-gtk` and are not pass criteria; keep them for
future bisects of loader, symbol, xkbcommon or GLib logging behaviour.

Build examples (from the repo root):

```sh
gcc -O2 -Wall -Wextra tests/gtk/probes/brk_probe.c -o build/diskbin/brk-probe
gcc -O2 -Wall -Wextra tests/gtk/probes/xkb_probe.c -o build/diskbin/xkb-probe \
    $(pkg-config --cflags --libs xkbcommon)
gcc -O2 -Wall -Wextra tests/gtk/probes/gmodule_probe.c -o build/diskbin/gmodule-probe \
    $(pkg-config --cflags --libs gmodule-2.0)
gcc -O2 -Wall -Wextra tests/gtk/probes/gtk_gmodule_probe.c -o build/diskbin/gtk-gmodule-probe \
    $(pkg-config --cflags --libs gtk+-3.0 gmodule-2.0)
gcc -O2 -Wall -Wextra tests/gtk/probes/dlsym_probe.c -o build/diskbin/dlsym-probe -ldl
gcc -O2 -Wall -Wextra tests/gtk/probes/glog_probe.c -o build/diskbin/glog-probe \
    $(pkg-config --cflags --libs glib-2.0)
```

Then inject with `hostfs --put HOST /bin/NAME` and `tools/mkdisk.py`, and run
`linux /disk/bin/NAME` in the guest.

`brk_probe` records the **old** collision: the in-tree ld.so used to live at
`0x600000`, a PIE main image started `brk` near `0x404000`, and a large glibc
heap overwrote the loader.  The current kernel maps ld.so at `0xE00000` and
caps `brk` below `0xDFF000`; `tests/linux/brk_probe.c` is the current
regression test.  This directory's copy is historical and may no longer fault.

The other probes established that the guest `g_module_symbol`, xkbcommon
mmap parsing and GLib critical logging paths work in isolation; the old GTK
failures were not a missing `gtk_progress_get_type` symbol (GTK probes that
symbol on purpose to reject GTK2 modules), but heap/loader corruption.
