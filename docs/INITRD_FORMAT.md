# FerrumOS initrd format v1

The initrd is embedded in the kernel image (`build/initrd.img`) and parsed at
boot. All integers are little-endian. The archive is 8-byte aligned.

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
    u32 reserved;
};                   // 88 bytes
```

Data begins after the entry table, aligned to 8. Directories may also be
created implicitly by paths. Paths are ASCII, maximum 63 bytes.
