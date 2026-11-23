# GTK blocker probes

These are small, host-buildable diagnostics used while bringing up GTK.  They
are not part of `make test-gtk` (except that the test builds the real GTK
probes separately); keep them for future bisects.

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
`linux /disk/bin/NAME` in the guest.  `brk_probe` is the important one: it
prints `initial=0x404000`, grows brk to `0x704000` and faults at a `0x60xxxx`
RIP because the kernel maps the heap over `ld-linux` at `0x600000`.

The other probes established that the guest `g_module_symbol`, xkbcommon
mmap parsing and GLib critical logging paths work in isolation; the GTK
failures were not a missing `gtk_progress_get_type` symbol (GTK probes that
symbol on purpose to reject GTK2 modules), but heap/loader corruption.
