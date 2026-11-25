# Native basic userland and editor gate

`make test-userland` boots the BIOS and UEFI images and runs two freestanding
native probes over serial:

1. `/bin/userprobe` invokes the real `cp`, `mv`, `rm`, `mkdir`, `rmdir`,
   `touch`, `find`, `which` and `less` binaries with `spawn_ex`, inspects the
   resulting VFS files and exit statuses, then pages a file and a piped stdin
   stream through real PTYs.  For the pipe case the probe makes the PTY its
   session controlling terminal so `less` can read keys from `/dev/tty` while
   its stdin is the pipe.
2. `/bin/editprobe` spawns `/bin/edit` on real PTYs and acts as the terminal:
   text/arrows/Home/End/PgUp/PgDn, insert/save/quit, unsaved-exit cancel and
   discard, unnamed save-as, M-S, search (literal and regex-lite), replace,
   goto, insert-file, mark/selection (including reverse-video bytes), cut and
   paste, undo/redo, indentation, justification, scrolling, help, error paths
   and exact termios restoration.

The serial console is not used for raw TUI input: the kernel shell console is
not a termios terminal.  A pass therefore means the editor was really driven
through a PTY line discipline; the saved file bytes and the restored termios
are checked after each editor exits.

Run a single firmware target with:

```
tests/userland/run.sh bios
tests/userland/run.sh uefi
```

Logs are written to `build/userland-bios.log` and `build/userland-uefi.log`.
