# Pinned wait-queue gate evidence

`waitq-gate.log` is the serial transcript from

```sh
make test-waitq
```

on `opt-waitq` against the 10,120,960-byte kernel built with
`kernel/src/waitq.rs`, the converted pipe/PTY/AF_UNIX paths and the
`waitqtest` shell command.  The gate passed on both firmware targets:

* line 82: `WAITQ-RESULT failures=0` (BIOS kernel queue selftest)
* line 118: `IPCWAIT-RESULT PASS failures=0` (BIOS wake/cancel probe)
* line 237: `WAITQ-RESULT failures=0` (UEFI kernel queue selftest)
* line 273: `IPCWAIT-RESULT PASS failures=0` (UEFI wake/cancel probe)

Both `linux: pid 2 exited (0)` lines follow the probe result.  The test also
requires every `IPCWAIT-OK GATE ...` marker, so removing or weakening a check
would fail the gate.
