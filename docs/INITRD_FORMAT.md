# FerrumOS initrd format v2 (compressed container)

`build/initrd.img` is embedded in the kernel image with `include_bytes!` and
consumed by `kernel/src/initrd.rs` + `kernel/src/vfs.rs`.  It is produced by
`tools/mkinitrd.py` and is little-endian and deterministic.

There are two layers:

1. **Archive v1** — the unchanged file/directory table and payloads.  The VFS
   parser still consumes exactly this format.
2. **Container v2** — an LZ4-compressed wrapper around the v1 archive.  This
   is what is normally stored in `build/initrd.img` and in the kernel image.

A plain v1 archive (starting with `FERRINIT`) is still accepted at boot and
used in place, so an old image keeps working without recompression.

## Container v2

```
struct Container {          // 40 bytes at file offset 0
    u64 magic;              // 0x32445254494E4946 = "FINITRD2"
    u32 version;            // 2
    u32 flags;              // 0 = LZ4 block; all other values rejected
    u64 raw_size;           // uncompressed archive bytes, 1..=16 MiB
    u64 enc_size;           // compressed payload bytes; must equal file_len - 40
    u32 crc32c;             // CRC-32C (Castagnoli) of the raw archive
    u32 reserved;           // 0
};
u8 payload[enc_size];       // one raw LZ4 block, no frame/checksum wrapper
```

The payload is the standard **LZ4 block format**:

* token: high nibble = literal length, low nibble = match length - 4;
* a nibble of 15 is followed by 255-continued extension bytes;
* literals follow the token/extension;
* then a 2-byte little-endian match offset (1..=65535, never 0);
* then the match length extension (if any);
* the block ends after the final literal-only sequence.

The encoder (`tools/mkinitrd.py`) is a deterministic greedy hash-chain matcher
with a 64 KiB window, 4-byte minimum match, 64 candidates per position and a
64-entry history per hash.  It emits one block for the whole archive; exact
choice of matches is not part of the ABI, only the byte stream is.

`raw_size` and `enc_size` are validated before any allocation/decompression.
`enc_size` must match the remaining file length exactly; trailing bytes are
rejected.  `crc32c` is checked after decompression and before the VFS sees the
bytes.  A mismatch is a hard `vfs::init` error (no partial mount).

## Boot-time handling and memory

`kernel/src/initrd.rs::image()`:

1. reads the first 8 bytes; `FERRINIT` returns the embedded slice directly
   (v1 fallback, zero copy);
2. otherwise validates the 40-byte container header (`FINITRD2`, version 2,
   flags 0, reserved 0, 0 < `raw_size` <= 16 MiB, `enc_size` within the LZ4
   worst-case bound and equal to the file tail);
3. allocates `ceil(raw_size / 4096)` physically contiguous pages with
   `pmm::alloc_contig` (identity-mapped, so no temporary mapping is needed);
4. LZ4-decodes into that run with bounds checks on every literal and match;
5. verifies CRC-32C and returns a `&'static [u8]` covering exactly
   `raw_size` bytes.

The buffer is **retained for the kernel lifetime** and never returned to the
PMM: `vfs::init` stores pointers into it in `Node.data`, and file reads are
zero-copy.  It is not tracked by the heap.  On any decode/CRC failure the
pages are freed and `vfs::init` returns an error.  The embedded compressed
copy remains in `.rodata`; only the decompressed copy is extra RAM.

Boot log (when compressed):

```
  initrd: 1408784 bytes from 276955 embedded (LZ4, crc32c 0xb676f36b)
```

Limits:

* maximum decompressed archive: **16 MiB** (4096 contiguous pages, matching
  `pmm::alloc_contig`'s cap).  `MAX_RAW` is duplicated in
  `tools/mkinitrd.py` and `kernel/src/initrd.rs`.  This is a structural cap;
  the 4 MiB kernel+stack linker assertion is the practical one.  At the
  current ~19.7% ratio and ~1.18 MiB of free low memory, the raw archive can
  grow by roughly 6 MiB before the kernel image would exceed 4 MiB.
* LZ4 offset window: 64 KiB (standard block format).
* maximum entries: 128; name length: 63 bytes; names absolute ASCII.
* allocation happens once, before the scheduler starts, after `heap::init`.
* CRC-32C is bitwise in the kernel (small code); the measured cost on the
  current ~1.4 MiB archive is about 1 ms under QEMU TCG (boot complete moved
  from 51 ms to 52 ms in the BIOS/UEFI suites).
* decompression is single-threaded and not interruptible; there is no demand
  paging or lazy decompression.

## Archive v1 (inside the container)

```
struct Header {
    u64 magic;       // 0x54494E4952524546 = "FERRINIT"
    u32 version;     // 1
    u32 count;       // <= 128
    u64 reserved;    // 0
};
struct Entry {       // count entries, immediately after Header
    char name[64];   // NUL-padded absolute path, e.g. "/bin/hello"
    u64 offset;      // absolute offset of file data from archive start
    u64 size;
    u32 mode;        // 0 = regular file, 1 = directory
    u32 reserved;    // 0
};                   // 88 bytes
```

Data begins after the entry table, aligned to 8.  Entries are sorted bytewise
by name.  Directories may also be created implicitly by paths.  `offset` for a
directory is 0 and `size` must be 0.  The VFS additionally checks that file
data stays within the decompressed slice; it does not require the data area
to be compact or entries to be in sorted order.

## Host tooling

Build the compressed image (the default):

```
python3 tools/mkinitrd.py -o build/initrd.img
```

Build a plain v1 archive (fallback/debugging):

```
python3 tools/mkinitrd.py --no-compress -o build/initrd.raw.img
```

Self-test (archive parse, LZ4 round-trip, corruption/truncation rejection):

```
python3 tools/mkinitrd.py --self-test
python3 tests/initrd/verify.py
```

`tests/initrd/verify.py` proves that the compressed output decodes to the
byte-identical `--no-compress` archive, that live `/bin` payloads match
`build/user/*.elf`, and that corrupt, truncated and oversized containers are
rejected with `ValueError` rather than crashing.

Note for host-side consumers: `build/initrd.img` is now a v2 container, so
tools that need the v1 archive (for example the ptrace harness
`user/tests/run_user_elf.py --initrd`) must call `decompress_image()` from
`tools/mkinitrd.py` first and parse the returned bytes.  The kernel ABI and
the VFS parse path are unchanged.

## Changing the format

When changing either layer, bump the relevant `version` and update all of:
`tools/mkinitrd.py`, `kernel/src/initrd.rs`, `kernel/src/vfs.rs`,
`docs/INITRD_FORMAT.md`, and `tests/initrd/verify.py`.  After a format or
archive-layout change delete `build/initrd.img` and `build/kernel.bin` (or run
`make clean`) so the embedded copy is rebuilt.
