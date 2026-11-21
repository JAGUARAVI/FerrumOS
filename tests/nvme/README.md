# NVMe end-to-end test

`nvme_test.py` boots FerrumOS in QEMU with a real emulated NVMe controller
(`-device nvme,drive=nvme0,serial=FERRUM01`) while the OS boot image stays on
IDE. It is self-contained (Python standard library plus QEMU) and does not
modify the build.

```sh
python3 tests/nvme/nvme_test.py --image build/ferrum-bios.img
python3 tests/nvme/nvme_test.py --image build/ferrum-uefi.img --mode uefi
python3 tests/nvme/nvme_test.py --image build/ferrum-bios.img --lba64
```

What the default run checks:

1. **NVMe present.** The scratch image is 16 MiB with `NVME-DISK-OK` at LBA 1.
   After the kernel logs its `nvme:` init line the test runs:
   - `nvme info` (model, serial, namespace capacity, LBA size, queues)
   - `nvme selftest` (must print `NVME SELFTEST OK`)
   - `nvme read 1 1` (hex dump shows the signature)
   - `nvme read 1 32` (16 KiB, exercises the PRP list)
   - `nvme write 2 0x5a` followed by an in-guest read-back
   - 18 further reads to wrap the 16-entry I/O completion queue and toggle
     its phase tag
   - `nvme write 0 0xaa` (must be refused)
2. **Host verification.** After shutdown the script reads the backing image
   directly and asserts that LBA 2 is 512 bytes of `0x5a`, that LBA 1 still
   contains the signature, and that LBA 0 is untouched.
3. **No NVMe device.** A second boot without `-device nvme` must log exactly
   one `nvme: no NVMe controller found` line and still reach a working shell.

`--lba64` adds a third boot with a sparse 2 TiB image and reads LBA `2**32`,
which proves the 64-bit LBA path in CDW10/CDW11.

Logs are written under `build/`:

- `build/nvme-<mode>-test.log` — summary
- `build/nvme-<mode>-with.log`, `...-none.log`, `...-lba64.log` — QEMU command,
  boot output and command transcripts
- `build/nvme-<mode>-*.qemu.log` — QEMU stderr

The script exits nonzero if any check fails. Use `--keep` to keep the
temporary work directory and scratch image for manual inspection.

Note: the kernel-side NVMe driver is polled (no MSI-X), uses one I/O queue
pair and namespace 1 only. See the driver header in `kernel/src/nvme.rs`.
