/* FerrumOS Boot ABI v1 handoff structures (see docs/ARCHITECTURE.md). */
#ifndef FERRUM_BOOTINFO_H
#define FERRUM_BOOTINFO_H

#include "efi.h"

#define FERRUM_BOOTINFO_MAGIC 0x534F4D5552524546ULL /* "FERRUMOS" LE */
#define FERRUM_BOOT_TYPE_UEFI 2
#define FERRUM_BOOT_VERSION   1

typedef struct __attribute__((packed)) {
    UINT64 magic;        /* 0   */
    UINT32 boot_type;    /* 8   */
    UINT32 version;      /* 12  */
    UINT64 kernel_phys;  /* 16  */
    UINT64 kernel_size;  /* 24  */
    UINT64 memmap_ptr;   /* 32  */
    UINT32 memmap_count; /* 40  */
    UINT32 memmap_stride;/* 44  */
    UINT64 fb_addr;      /* 48  */
    UINT32 fb_width;     /* 56  */
    UINT32 fb_height;    /* 60  */
    UINT32 fb_pitch;     /* 64  */
    UINT32 fb_bpp;       /* 68  */
    UINT32 fb_red_mask;  /* 72  */
    UINT32 fb_green_mask;/* 76  */
    UINT32 fb_blue_mask; /* 80  */
    UINT32 fb_present;   /* 84  */
    UINT64 rsdp;         /* 88  */
    UINT64 tsc_hz;       /* 96  */
    UINT64 reserved[3];  /* 104 */
} BootInfo;

typedef struct __attribute__((packed)) {
    UINT64 base; /* 0  */
    UINT64 len;  /* 8  */
    UINT32 type; /* 16 */
    UINT32 attr; /* 20 */
} MemMapEntry;

_Static_assert(sizeof(BootInfo) == 128, "BootInfo must be 128 bytes");
_Static_assert(sizeof(MemMapEntry) == 24, "MemMapEntry must be 24 bytes");

#endif /* FERRUM_BOOTINFO_H */
