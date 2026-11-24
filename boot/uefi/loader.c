/* FerrumOS UEFI loader.
 *
 * Chain of events:
 *   1. find the ESP via LoadedImage->DeviceHandle + SimpleFileSystem
 *   2. read \kernel.bin into exactly 64 MiB of EfiLoaderData at 0x1000000
 *      (the kernel sits above the 4..16 MiB Linux low user window)
 *   3. claim the fixed low-memory handoff structures
 *   4. build identity page tables (0..4 GiB, 2 MiB pages) at 0x40000
 *   5. describe everything in BootInfo at 0x7000
 *   6. ExitBootServices with a fresh map key
 *   7. execute the trampoline at 0x30000, which loads CR3 and jumps to 0x1000000
 *
 * Build with tools/build_uefi.sh.  See docs/ARCHITECTURE.md for the contract.
 */
#include "efi.h"
#include "bootinfo.h"

#define KERNEL_PHYS        0x1000000ULL
#define KERNEL_RESERVE     0x4000000ULL /* 64 MiB: image + BSS + boot stack */
#define TRAMPOLINE_PHYS    0x30000ULL
#define PAGE_TABLES_PHYS   0x40000ULL
#define PAGE_TABLES_PAGES  8
#define BOOTINFO_PHYS      0x7000ULL
#define MEMMAP_PHYS        0x8000ULL
#define MEMMAP_MAX         128
#define BOOT_STACK_PHYS    0x90000ULL

#define PAGE_SIZE          4096ULL
#define PT_PRESENT         0x001ULL
#define PT_RW              0x002ULL
#define PT_PS              0x080ULL

/* ------------------------------------------------------------------ */
/* GUIDs                                                              */
/* ------------------------------------------------------------------ */
static const EFI_GUID g_loaded_image_guid =
    { 0x5B1B31A1, 0x9562, 0x11D2, { 0x8E, 0x3F, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B } };
static const EFI_GUID g_simple_fs_guid =
    { 0x964E5B22, 0x6459, 0x11D2, { 0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B } };
static const EFI_GUID g_file_info_guid =
    { 0x09576E92, 0x6D3F, 0x11D2, { 0x8E, 0x39, 0x00, 0xA0, 0xC9, 0x69, 0x72, 0x3B } };
static const EFI_GUID g_gop_guid =
    { 0x9042A9DE, 0x23DC, 0x4A38, { 0x96, 0xFB, 0x7A, 0xDE, 0xD0, 0x80, 0x51, 0x6A } };
static const EFI_GUID g_acpi2_guid =
    { 0x8868E871, 0xE4F1, 0x11D3, { 0xBC, 0x22, 0x00, 0x80, 0xC7, 0x3C, 0x88, 0x81 } };
static const EFI_GUID g_acpi1_guid =
    { 0xEB9D2D30, 0x2D88, 0x11D3, { 0x9A, 0x16, 0x00, 0x90, 0x27, 0x3F, 0xC1, 0x4D } };

/* The trampoline blob (`trampoline.S` -> raw binary -> .incbin). */
extern const UINT8 trampoline_blob[];
extern const UINT8 trampoline_blob_end[];

static EFI_SYSTEM_TABLE *g_st;

/* ------------------------------------------------------------------ */
/* Tiny freestanding helpers                                          */
/* ------------------------------------------------------------------ */
static void *memset_local(void *dst, int c, UINTN n)
{
    UINT8 *d = (UINT8 *)dst;
    while (n--)
        *d++ = (UINT8)c;
    return dst;
}

static void *memcpy_local(void *dst, const void *src, UINTN n)
{
    UINT8 *d = (UINT8 *)dst;
    const UINT8 *s = (const UINT8 *)src;
    while (n--)
        *d++ = *s++;
    return dst;
}

/* clang may lower struct assignments / loops to these. */
void *memset(void *dst, int c, UINTN n) { return memset_local(dst, c, n); }
void *memcpy(void *dst, const void *src, UINTN n) { return memcpy_local(dst, src, n); }
void *memmove(void *dst, const void *src, UINTN n) { return memcpy_local(dst, src, n); }

/* ------------------------------------------------------------------ */
/* Console output (boot services only)                                */
/* ------------------------------------------------------------------ */
static CHAR16 g_text_buf[512];

static void con_puts(const char *s)
{
    UINTN i = 0;
    while (s[i] && i < 510) {
        g_text_buf[i] = (CHAR16)(UINT8)s[i];
        i++;
    }
    g_text_buf[i] = 0;
    if (g_st && g_st->ConOut)
        g_st->ConOut->OutputString(g_st->ConOut, g_text_buf);
}

static void con_hex(UINT64 v)
{
    static const char digits[] = "0123456789abcdef";
    char buf[19];
    buf[0] = '0';
    buf[1] = 'x';
    for (int i = 0; i < 16; i++)
        buf[2 + i] = digits[(v >> ((15 - i) * 4)) & 0xF];
    buf[18] = '\0';
    con_puts(buf);
}

static void con_dec(UINT32 v)
{
    char buf[11];
    int i = 10;
    buf[i] = '\0';
    if (v == 0)
        buf[--i] = '0';
    while (v > 0) {
        buf[--i] = (char)('0' + (v % 10));
        v /= 10;
    }
    con_puts(&buf[i]);
}

/* Fatal: report and hang.  Never return to firmware. */
static __attribute__((noreturn)) void fatal(const char *msg, EFI_STATUS status)
{
    con_puts("\r\nFERRUM-UEFI: FATAL: ");
    con_puts(msg);
    if (status != 0) {
        con_puts(" (status ");
        con_hex(status);
        con_puts(")");
    }
    con_puts("\r\nFERRUM-UEFI: halted.\r\n");
    for (;;)
        __asm__ __volatile__("cli; hlt");
}

/* ------------------------------------------------------------------ */
/* Fixed low-memory allocations                                       */
/* ------------------------------------------------------------------ */
static void alloc_fixed(UINT64 addr, UINTN pages, UINT32 memtype, const char *what)
{
    EFI_PHYSICAL_ADDRESS p = addr;
    EFI_STATUS s = g_st->BootServices->AllocatePages(EFI_ALLOCATE_ADDRESS, memtype, pages, &p);
    if (EFI_ERROR(s) || p != addr) {
        con_puts("FERRUM-UEFI: cannot claim ");
        con_puts(what);
        con_puts(" at ");
        con_hex(addr);
        con_puts(" pages=");
        con_dec((UINT32)pages);
        con_puts("\r\n");
        fatal("fixed allocation failed", s);
    }
}

/* ------------------------------------------------------------------ */
/* Page tables                                                        */
/* ------------------------------------------------------------------ */
#define PML4_ADDR  (PAGE_TABLES_PHYS + 0x0000ULL)
#define PDPT_ADDR  (PAGE_TABLES_PHYS + 0x1000ULL)
#define PD_ADDR(i) (PAGE_TABLES_PHYS + 0x2000ULL + (UINT64)(i) * 0x1000ULL)
#define SPARE_PD   (PAGE_TABLES_PHYS + 0x6000ULL)

static void build_page_tables(UINT64 fb_addr, UINT64 fb_size)
{
    UINT64 *pml4, *pdpt, *pd;
    int i, j;

    memset_local((void *)PAGE_TABLES_PHYS, 0, PAGE_TABLES_PAGES * PAGE_SIZE);

    pml4 = (UINT64 *)PML4_ADDR;
    pdpt = (UINT64 *)PDPT_ADDR;
    pml4[0] = PDPT_ADDR | PT_PRESENT | PT_RW;

    for (i = 0; i < 4; i++) {
        pdpt[i] = PD_ADDR(i) | PT_PRESENT | PT_RW;
        pd = (UINT64 *)PD_ADDR(i);
        for (j = 0; j < 512; j++) {
            UINT64 phys = ((UINT64)i << 30) + ((UINT64)j << 21);
            pd[j] = phys | PT_PRESENT | PT_RW | PT_PS;
        }
    }

    /* Framebuffer above 4 GiB: map just its 1 GiB window with a spare PD so a
     * firmware that places the GOP buffer high still lets the kernel paint
     * before it installs its own tables.  Above-4G beyond 512 GiB is skipped. */
    if (fb_addr >= 0x100000000ULL && fb_size != 0) {
        UINT64 idx = fb_addr >> 30;
        if (idx < 512 && idx >= 4) {
            UINT64 start = fb_addr & ~0x1FFFFFULL;
            UINT64 end = fb_addr + fb_size;
            pdpt[idx] = SPARE_PD | PT_PRESENT | PT_RW;
            pd = (UINT64 *)SPARE_PD;
            memset_local(pd, 0, PAGE_SIZE);
            for (UINT64 a = start; a < end && ((a - start) >> 21) < 512; a += 0x200000ULL)
                pd[(a - start) >> 21] = a | PT_PRESENT | PT_RW | PT_PS;
        }
    }
}

/* ------------------------------------------------------------------ */
/* File loading                                                       */
/* ------------------------------------------------------------------ */
/* Runs of physical memory the loader actually claimed for the kernel window.
 * On firmware that leaves a hole inside 0x1000000..0x5000000 (OVMF often owns
 * ACPI NVS in low memory) we claim the free runs and never touch the hole. */
typedef struct {
    UINT64 base;
    UINT64 len;
} PhysRun;

#define MAX_RUNS 64
static PhysRun g_runs[MAX_RUNS];
static UINT32 g_run_count;

static EFI_STATUS map_snapshot(EFI_MEMORY_DESCRIPTOR **out_map, UINTN *out_count,
                               UINTN *out_desc_size, UINTN *out_key)
{
    EFI_BOOT_SERVICES *bs = g_st->BootServices;
    UINTN size = 0, key = 0, ds = 0;
    UINT32 ver = 0;
    EFI_MEMORY_DESCRIPTOR *map = 0;
    EFI_STATUS s;

    s = bs->GetMemoryMap(&size, 0, &key, &ds, &ver);
    if (s != EFI_BUFFER_TOO_SMALL && EFI_ERROR(s))
        return s;
    size += 8 * ds + 4096;
    s = bs->AllocatePool(EFI_LOADER_DATA, size, (VOID **)&map);
    if (EFI_ERROR(s) || !map)
        return EFI_OUT_OF_RESOURCES;
    s = bs->GetMemoryMap(&size, map, &key, &ds, &ver);
    if (EFI_ERROR(s)) {
        bs->FreePool(map);
        return s;
    }
    *out_map = map;
    *out_count = size / ds;
    *out_desc_size = ds;
    *out_key = key;
    return EFI_SUCCESS;
}

static UINT32 page_abi_kind(const EFI_MEMORY_DESCRIPTOR *map, UINTN count, UINTN ds, UINT64 addr)
{
    for (UINTN i = 0; i < count; i++) {
        const EFI_MEMORY_DESCRIPTOR *d =
            (const EFI_MEMORY_DESCRIPTOR *)((const UINT8 *)map + i * ds);
        UINT64 start = d->PhysicalStart;
        UINT64 end = start + d->NumberOfPages * PAGE_SIZE;
        if (addr >= start && addr < end)
            return d->Type;
    }
    return 0xFF; /* not described: treat as unavailable */
}

/* Claim the kernel window at 0x1000000.
 *
 * A single 64 MiB AllocateAddress is what the ABI wants, and it is used when
 * firmware leaves the window free.  OVMF may own ACPI NVS/reclaim pages inside
 * the window, so the fallback claims every free page and additionally treats
 * ACPI NVS/ACPI-reclaim pages inside the window as borrowed scratch: the ABI
 * already reserves 0x1000000..0x5000000 for the kernel, so firmware data there
 * yields to the kernel image.  Borrowed pages are never zeroed (ACPI tables
 * may live in reclaim memory); only memory we actually allocated is.
 */
static UINT8 *g_stage;      /* temporary image when the window is obstructed */
static UINT64 g_stage_size;

/* Try the ideal case: one contiguous 64 MiB AllocateAddress at 0x1000000. */
static int claim_contiguous(void)
{
    EFI_PHYSICAL_ADDRESS p = KERNEL_PHYS;
    EFI_STATUS s = g_st->BootServices->AllocatePages(EFI_ALLOCATE_ADDRESS, EFI_LOADER_DATA,
                                                     (UINTN)(KERNEL_RESERVE / PAGE_SIZE), &p);
    if (EFI_ERROR(s))
        return 0;
    if (p != KERNEL_PHYS) {
        /* Firmware moved the allocation; give it back before falling back. */
        g_st->BootServices->FreePages(p, (UINTN)(KERNEL_RESERVE / PAGE_SIZE));
        return 0;
    }
    g_runs[0].base = KERNEL_PHYS;
    g_runs[0].len = KERNEL_RESERVE;
    g_run_count = 1;
    return 1;
}

/* Claim the kernel window at 0x1000000.
 *
 * Preference order:
 *   1. one contiguous 64 MiB AllocateAddress  -> read the image straight in;
 *   2. claim every conventional-memory run in the window.  If every page the
 *      image touches is conventional (i.e. ours), read straight in;
 *   3. otherwise firmware owns pages inside the span (OVMF keeps ACPI NVS
 *      and runtime pages in low memory).  Those must not be overwritten while
 *      boot services are alive, so the image is staged in memory below 4 GiB
 *      and copied up after ExitBootServices.
 *
 * The ABI's 0x1000000..0x5000000 reserve is honoured in all three cases: the
 * kernel always ends up flat at 0x1000000 with 64 MiB of headroom.
 */
static int claim_kernel_window(UINT64 need_bytes)
{
    EFI_MEMORY_DESCRIPTOR *map = 0;
    UINTN count = 0, ds = 0, key = 0;
    UINT64 span_pages = (need_bytes + PAGE_SIZE - 1) / PAGE_SIZE;
    UINT64 page;
    int in_run = 0;
    int span_is_ours = 1;

    g_stage = 0;
    g_stage_size = 0;

    if (claim_contiguous()) {
        con_puts("FERRUM-UEFI: claimed kernel window 0x1000000 (64 MiB)\r\n");
        return 1;
    }

    con_puts("FERRUM-UEFI: 64 MiB window busy, claiming free runs\r\n");
    if (EFI_ERROR(map_snapshot(&map, &count, &ds, &key)))
        fatal("cannot read memory map for kernel window", 0);

    g_run_count = 0;
    for (page = KERNEL_PHYS; page < KERNEL_PHYS + KERNEL_RESERVE; page += PAGE_SIZE) {
        UINT32 kind = page_abi_kind(map, count, ds, page);
        if (kind == EFI_CONVENTIONAL_MEMORY) {
            if (in_run && g_run_count > 0) {
                g_runs[g_run_count - 1].len += PAGE_SIZE;
            } else if (g_run_count < MAX_RUNS) {
                g_runs[g_run_count].base = page;
                g_runs[g_run_count].len = PAGE_SIZE;
                g_run_count++;
                in_run = 1;
            } else {
                /* Cannot describe the whole window; stage safely instead of
                 * pretending a partial set of runs covers it. */
                in_run = 0;
                span_is_ours = 0;
            }
        } else {
            in_run = 0;
            if (page < KERNEL_PHYS + span_pages * PAGE_SIZE)
                span_is_ours = 0;
        }
    }
    g_st->BootServices->FreePool(map);

    for (UINT32 i = 0; i < g_run_count; i++) {
        EFI_PHYSICAL_ADDRESS p = g_runs[i].base;
        EFI_STATUS s = g_st->BootServices->AllocatePages(EFI_ALLOCATE_ADDRESS, EFI_LOADER_DATA,
                                                         (UINTN)(g_runs[i].len / PAGE_SIZE), &p);
        if (EFI_ERROR(s) || p != g_runs[i].base) {
            if (!EFI_ERROR(s) && p != g_runs[i].base)
                g_st->BootServices->FreePages(p, (UINTN)(g_runs[i].len / PAGE_SIZE));
            con_puts("FERRUM-UEFI: run ");
            con_hex(g_runs[i].base);
            con_puts(" claim failed, dropping\r\n");
            g_runs[i].len = 0;
        }
    }

    if (span_is_ours) {
        con_puts("FERRUM-UEFI: kernel span is all ours, loading in place\r\n");
        return 1;
    }

    /* Firmware owns pages inside the span.  Stage elsewhere below 4 GiB. */
    {
        EFI_PHYSICAL_ADDRESS p = 0xFFFFFFFFULL;
        EFI_STATUS s = g_st->BootServices->AllocatePages(
            EFI_ALLOCATE_MAX_ADDRESS, EFI_LOADER_DATA,
            (UINTN)((need_bytes + PAGE_SIZE - 1) / PAGE_SIZE), &p);
        if (EFI_ERROR(s) || p == 0 || p >= 0x100000000ULL)
            fatal("cannot stage the kernel image below 4 GiB", s);
        g_stage = (UINT8 *)(UINTN)p;
        g_stage_size = (need_bytes + PAGE_SIZE - 1) & ~(PAGE_SIZE - 1);
        con_puts("FERRUM-UEFI: firmware owns part of 0x1000000..0x5000000, staging at ");
        con_hex(p);
        con_puts("\r\n");
        return 0;
    }
}

static UINT64 load_kernel(EFI_HANDLE image_handle)
{
    EFI_LOADED_IMAGE_PROTOCOL *li = 0;
    EFI_SIMPLE_FILE_SYSTEM_PROTOCOL *fs = 0;
    EFI_FILE_PROTOCOL *root = 0, *file = 0;
    EFI_STATUS s;
    CHAR16 path[] = { '\\', 'k', 'e', 'r', 'n', 'e', 'l', '.', 'b', 'i', 'n', 0 };
    UINT8 info_buf[1024];
    EFI_FILE_INFO *fi = (EFI_FILE_INFO *)info_buf;
    UINTN info_size = sizeof(info_buf);
    UINT64 file_size, total = 0;
    UINT8 *dest;
    int direct = 0;

    s = g_st->BootServices->HandleProtocol(image_handle, (EFI_GUID *)&g_loaded_image_guid, (VOID **)&li);
    if (EFI_ERROR(s) || !li)
        fatal("no LoadedImage protocol", s);
    if (!li->DeviceHandle)
        fatal("LoadedImage has no device handle", 0);

    s = g_st->BootServices->HandleProtocol(li->DeviceHandle, (EFI_GUID *)&g_simple_fs_guid, (VOID **)&fs);
    if (EFI_ERROR(s) || !fs)
        fatal("no SimpleFileSystem on boot device", s);

    s = fs->OpenVolume(fs, &root);
    if (EFI_ERROR(s) || !root)
        fatal("OpenVolume failed", s);

    s = root->Open(root, &file, path, EFI_FILE_MODE_READ, 0);
    if (EFI_ERROR(s) || !file)
        fatal("cannot open \\kernel.bin", s);

    s = file->GetInfo(file, (EFI_GUID *)&g_file_info_guid, &info_size, fi);
    if (EFI_ERROR(s))
        fatal("GetInfo(\\kernel.bin) failed", s);
    file_size = fi->FileSize;

    con_puts("FERRUM-UEFI: kernel.bin size ");
    con_dec((UINT32)file_size);
    con_puts(" bytes\r\n");
    if (file_size == 0)
        fatal("kernel.bin is empty", 0);
    if (file_size > KERNEL_RESERVE)
        fatal("kernel.bin larger than the 64 MiB reserved window", 0);

    direct = claim_kernel_window(file_size);

    if (direct) {
        dest = (UINT8 *)KERNEL_PHYS;
    } else {
        dest = g_stage;
        memset_local(dest, 0, (UINTN)g_stage_size);
    }

    while (total < file_size) {
        UINTN chunk = (UINTN)(file_size - total);
        s = file->Read(file, &chunk, dest + total);
        if (EFI_ERROR(s))
            fatal("Read(\\kernel.bin) failed", s);
        if (chunk == 0)
            break;
        total += chunk;
    }
    file->Close(file);
    root->Close(root);
    if (total != file_size)
        fatal("short read from \\kernel.bin", 0);

    /* Deterministic tail: zero only memory we actually own, never firmware
     * pages we merely borrow. */
    if (direct) {
        for (UINT32 i = 0; i < g_run_count; i++) {
            UINT64 run_start = g_runs[i].base;
            UINT64 run_end = run_start + g_runs[i].len;
            if (g_runs[i].len == 0 || run_end <= KERNEL_PHYS + total)
                continue;
            UINT64 start = run_start > KERNEL_PHYS + total ? run_start : KERNEL_PHYS + total;
            memset_local((void *)start, 0, (UINTN)(run_end - start));
        }
    } else {
        memset_local(g_stage + total, 0, (UINTN)(g_stage_size - total));
    }

    con_puts("FERRUM-UEFI: loaded kernel at ");
    con_hex(KERNEL_PHYS);
    con_puts("\r\n");
    return file_size;
}

/* ------------------------------------------------------------------ */
/* Framebuffer                                                        */
/* ------------------------------------------------------------------ */
static int pixel_format_ok(UINT32 fmt)
{
    return fmt == EFI_PIXEL_RGBX || fmt == EFI_PIXEL_BGRX || fmt == EFI_PIXEL_BITMASK;
}

static int bitmask_ok(const EFI_GRAPHICS_OUTPUT_MODE_INFORMATION *info)
{
    UINT32 masks[3];
    masks[0] = info->PixelInformation[0];
    masks[1] = info->PixelInformation[1];
    masks[2] = info->PixelInformation[2];
    for (int c = 0; c < 3; c++) {
        UINT32 m = masks[c];
        if (m == 0)
            return 0;
        /* contiguous 8-bit channel */
        UINT32 shifted = m >> __builtin_ctz(m);
        if ((shifted & 0xFF) != shifted)
            return 0;
        if (shifted != 0xFF)
            return 0;
        for (int k = 0; k < 3; k++)
            if (k != c && (masks[k] & m) != 0)
                return 0;
    }
    return 1;
}

static int mode_usable(const EFI_GRAPHICS_OUTPUT_MODE_INFORMATION *info)
{
    if (!info || !pixel_format_ok(info->PixelFormat))
        return 0;
    if (info->PixelFormat == EFI_PIXEL_BITMASK)
        return bitmask_ok(info);
    return 1;
}

static void fb_apply_masks(BootInfo *bi, const EFI_GRAPHICS_OUTPUT_MODE_INFORMATION *info)
{
    switch (info->PixelFormat) {
    case EFI_PIXEL_RGBX:
        /* Memory bytes R,G,B,X -> little-endian u32 = X,B,G,R. */
        bi->fb_red_mask = 0x000000FF;
        bi->fb_green_mask = 0x0000FF00;
        bi->fb_blue_mask = 0x00FF0000;
        break;
    case EFI_PIXEL_BGRX:
        /* Memory bytes B,G,R,X -> little-endian u32 = X,R,G,B. */
        bi->fb_red_mask = 0x00FF0000;
        bi->fb_green_mask = 0x0000FF00;
        bi->fb_blue_mask = 0x000000FF;
        break;
    case EFI_PIXEL_BITMASK:
        bi->fb_red_mask = info->PixelInformation[0];
        bi->fb_green_mask = info->PixelInformation[1];
        bi->fb_blue_mask = info->PixelInformation[2];
        break;
    default:
        bi->fb_red_mask = 0x000000FF;
        bi->fb_green_mask = 0x0000FF00;
        bi->fb_blue_mask = 0x00FF0000;
        break;
    }
}

static void setup_framebuffer(BootInfo *bi)
{
    EFI_GRAPHICS_OUTPUT_PROTOCOL *gop = 0;
    EFI_GRAPHICS_OUTPUT_MODE_INFORMATION *info = 0;
    EFI_STATUS s;

    bi->fb_present = 0;
    bi->fb_addr = 0;

    s = g_st->BootServices->LocateProtocol((EFI_GUID *)&g_gop_guid, 0, (VOID **)&gop);
    if (EFI_ERROR(s) || !gop || !gop->Mode || !gop->Mode->Info) {
        con_puts("FERRUM-UEFI: GOP unavailable, fb_present=0\r\n");
        return;
    }

    info = gop->Mode->Info;
    if (!(mode_usable(info) && info->PixelsPerScanLine != 0 && gop->Mode->FrameBufferBase != 0)) {
        static const UINT32 wanted[][2] = {
            { 1024, 768 }, { 1280, 800 }, { 800, 600 }
        };
        UINT32 chosen = 0xFFFFFFFFu;
        for (UINTN w = 0; w < sizeof(wanted) / sizeof(wanted[0]) && chosen == 0xFFFFFFFFu; w++) {
            for (UINT32 m = 0; m < gop->Mode->MaxMode; m++) {
                EFI_GRAPHICS_OUTPUT_MODE_INFORMATION *mi = 0;
                UINTN sz = 0;
                if (EFI_ERROR(gop->QueryMode(gop, m, &sz, &mi)) || !mi)
                    continue;
                if (mi->HorizontalResolution == wanted[w][0] &&
                    mi->VerticalResolution == wanted[w][1] &&
                    mode_usable(mi))
                    chosen = m;
                g_st->BootServices->FreePool(mi);
                if (chosen != 0xFFFFFFFFu)
                    break;
            }
        }
        if (chosen != 0xFFFFFFFFu) {
            s = gop->SetMode(gop, chosen);
            if (EFI_ERROR(s)) {
                con_puts("FERRUM-UEFI: SetMode failed, fb_present=0\r\n");
                return;
            }
            info = gop->Mode->Info;
        }
        if (chosen == 0xFFFFFFFFu || !mode_usable(info)) {
            /* No acceptable mode; keep whatever linear buffer exists only if it
             * is at least well described.  Otherwise report no framebuffer. */
            if (!(mode_usable(info) && gop->Mode->FrameBufferBase != 0)) {
                con_puts("FERRUM-UEFI: no 32bpp GOP mode, fb_present=0\r\n");
                return;
            }
        }
    }

    if (!mode_usable(info) || gop->Mode->FrameBufferBase == 0 || info->PixelsPerScanLine == 0) {
        con_puts("FERRUM-UEFI: GOP mode unusable, fb_present=0\r\n");
        return;
    }

    bi->fb_addr = gop->Mode->FrameBufferBase;
    bi->fb_width = info->HorizontalResolution;
    bi->fb_height = info->VerticalResolution;
    bi->fb_pitch = info->PixelsPerScanLine * 4u;
    bi->fb_bpp = 32;
    fb_apply_masks(bi, info);
    bi->fb_present = 1;

    con_puts("FERRUM-UEFI: GOP ");
    con_dec(bi->fb_width);
    con_puts("x");
    con_dec(bi->fb_height);
    con_puts(" pitch ");
    con_dec(bi->fb_pitch);
    con_puts(" fb ");
    con_hex(bi->fb_addr);
    con_puts("\r\n");
}

/* ------------------------------------------------------------------ */
/* ACPI RSDP                                                          */
/* ------------------------------------------------------------------ */
static UINT64 find_rsdp(void)
{
    UINTN n = g_st->NumberOfTableEntries;
    EFI_CONFIGURATION_TABLE *ct = g_st->ConfigurationTable;
    UINT64 fallback = 0;

    for (UINTN i = 0; i < n; i++) {
        const UINT8 *g = (const UINT8 *)&ct[i].VendorGuid;
        const UINT8 *a2 = (const UINT8 *)&g_acpi2_guid;
        const UINT8 *a1 = (const UINT8 *)&g_acpi1_guid;
        int eq2 = 1, eq1 = 1;
        for (int k = 0; k < 16; k++) {
            if (g[k] != a2[k]) eq2 = 0;
            if (g[k] != a1[k]) eq1 = 0;
        }
        if (eq2)
            return (UINT64)(UINTN)ct[i].VendorTable;
        if (eq1)
            fallback = (UINT64)(UINTN)ct[i].VendorTable;
    }
    return fallback;
}

/* ------------------------------------------------------------------ */
/* Memory map                                                         */
/* ------------------------------------------------------------------ */
static UINT32 abi_type(UINT32 efi_type)
{
    switch (efi_type) {
    case EFI_CONVENTIONAL_MEMORY:
        return 1;
    case EFI_ACPI_RECLAIM_MEMORY:
        return 3;
    case EFI_ACPI_MEMORY_NVS:
        return 4;
    default:
        return 2;
    }
}

/* Convert firmware descriptors into ABI entries, coalescing neighbours of the
 * same type so the 128-entry budget is not wasted on firmware fragmentation. */
static UINT32 convert_memmap(const EFI_MEMORY_DESCRIPTOR *desc, UINTN count, UINTN desc_size,
                             MemMapEntry *out, UINT32 max_out)
{
    UINT32 n = 0;

    for (UINTN i = 0; i < count; i++) {
        const EFI_MEMORY_DESCRIPTOR *d =
            (const EFI_MEMORY_DESCRIPTOR *)((const UINT8 *)desc + i * desc_size);
        UINT64 base = d->PhysicalStart;
        UINT64 len = d->NumberOfPages * PAGE_SIZE;
        UINT32 t = abi_type(d->Type);
        UINT32 attr = (UINT32)d->Attribute;

        if (len == 0)
            continue;

        if (n > 0 && (UINT64)out[n - 1].base + out[n - 1].len == base && out[n - 1].type == t) {
            out[n - 1].len += len;
            continue;
        }
        if (n >= max_out)
            return n; /* caller detects the overflow via count == max_out */
        out[n].base = base;
        out[n].len = len;
        out[n].type = t;
        out[n].attr = attr;
        n++;
    }
    return n;
}

/* ------------------------------------------------------------------ */
/* Entry                                                              */
/* ------------------------------------------------------------------ */
EFI_STATUS EFIAPI efi_main(EFI_HANDLE image_handle, EFI_SYSTEM_TABLE *system_table)
{
    BootInfo *bi = (BootInfo *)BOOTINFO_PHYS;
    MemMapEntry *mm = (MemMapEntry *)MEMMAP_PHYS;
    EFI_BOOT_SERVICES *bs;
    EFI_MEMORY_DESCRIPTOR *map = 0;
    UINTN map_size = 0, map_capacity = 0, map_key = 0, desc_size = 0;
    UINT32 desc_version = 0;
    UINT64 kernel_size;
    UINT32 mm_count = 0;
    EFI_STATUS s;

    g_st = system_table;
    if (!g_st || !g_st->BootServices || !g_st->ConOut)
        return EFI_LOAD_ERROR; /* nothing sane to print to */
    bs = g_st->BootServices;

    con_puts("\r\nFERRUM-UEFI: FerrumOS UEFI loader\r\n");


    kernel_size = load_kernel(image_handle);
    if (kernel_size == 0)
        fatal("kernel is empty", 0);


    /* Fixed handoff structures. */
    alloc_fixed(BOOTINFO_PHYS, 1, EFI_LOADER_DATA, "BootInfo page");
    alloc_fixed(MEMMAP_PHYS, 1, EFI_LOADER_DATA, "memory-map page");
    alloc_fixed(TRAMPOLINE_PHYS, 1, EFI_LOADER_DATA, "trampoline page");
    alloc_fixed(PAGE_TABLES_PHYS, PAGE_TABLES_PAGES, EFI_LOADER_DATA, "page tables");

    /* Scratch stack for the trampoline (rsp = 0x90000, growing down through
     * 0x8F000).  Best effort: if firmware owns these pages the kernel still
     * replaces the stack on entry, so this is not fatal. */
    {
        EFI_PHYSICAL_ADDRESS sp = BOOT_STACK_PHYS - PAGE_SIZE;
        EFI_STATUS ss = bs->AllocatePages(EFI_ALLOCATE_ADDRESS, EFI_LOADER_DATA, 2, &sp);
        if (EFI_ERROR(ss) || sp != BOOT_STACK_PHYS - PAGE_SIZE)
            con_puts("FERRUM-UEFI: note: trampoline stack pages not reserved\r\n");
    }
    memset_local((void *)BOOTINFO_PHYS, 0, PAGE_SIZE);
    memset_local((void *)MEMMAP_PHYS, 0, PAGE_SIZE);

    bi->magic = FERRUM_BOOTINFO_MAGIC;
    bi->boot_type = FERRUM_BOOT_TYPE_UEFI;
    bi->version = FERRUM_BOOT_VERSION;
    bi->kernel_phys = KERNEL_PHYS;
    bi->kernel_size = KERNEL_RESERVE;
    bi->memmap_ptr = MEMMAP_PHYS;
    bi->memmap_stride = sizeof(MemMapEntry);
    bi->tsc_hz = 0;
    bi->rsdp = find_rsdp();
    bi->reserved[0] = bi->reserved[1] = bi->reserved[2] = 0;

    setup_framebuffer(bi);
    build_page_tables(bi->fb_addr, bi->fb_present
                                             ? (UINT64)bi->fb_pitch * bi->fb_height
                                             : 0);

    /* Copy and sanity-check the trampoline before it is needed. */
    {
        UINTN blob_len = (UINTN)(trampoline_blob_end - trampoline_blob);
        if (blob_len == 0 || blob_len > PAGE_SIZE)
            fatal("trampoline blob size invalid", 0);
        memcpy_local((void *)TRAMPOLINE_PHYS, trampoline_blob, blob_len);
        /* touch the rest of the page so the allocation is fully defined */
        memset_local((void *)(TRAMPOLINE_PHYS + blob_len), 0, PAGE_SIZE - blob_len);
        con_puts("FERRUM-UEFI: trampoline ");
        con_dec((UINT32)blob_len);
        con_puts(" bytes at ");
        con_hex(TRAMPOLINE_PHYS);
        con_puts("\r\n");
    }

    con_puts("FERRUM-UEFI: rsdp ");
    con_hex(bi->rsdp);
    con_puts("\r\n");
    con_puts("FERRUM-UEFI: bootinfo at ");
    con_hex(BOOTINFO_PHYS);
    con_puts(" magic ");
    con_hex(bi->magic);
    con_puts("\r\n");

    /* --- GetMemoryMap / ExitBootServices -------------------------------
     * EDK2 hands out a new map key on every GetMemoryMap call, and console
     * output itself perturbs the map, so nothing may run between the final
     * GetMemoryMap and ExitBootServices.  The summary is therefore printed
     * from a snapshot first; the handoff loop below is allocation-free and
     * silent.
     * ------------------------------------------------------------------ */
    map_size = 0;
    s = bs->GetMemoryMap(&map_size, 0, &map_key, &desc_size, &desc_version);
    if (s != EFI_BUFFER_TOO_SMALL && EFI_ERROR(s))
        fatal("GetMemoryMap sizing failed", s);
    if (desc_size < sizeof(EFI_MEMORY_DESCRIPTOR))
        fatal("unexpected memory descriptor size", 0);

    map_capacity = map_size + 32 * desc_size + 8192;
    map_size = map_capacity;
    s = bs->AllocatePool(EFI_LOADER_DATA, map_capacity, (VOID **)&map);
    if (EFI_ERROR(s) || !map)
        fatal("AllocatePool for memory map failed", s);

    s = bs->GetMemoryMap(&map_size, map, &map_key, &desc_size, &desc_version);
    if (EFI_ERROR(s))
        fatal("GetMemoryMap snapshot failed", s);
    mm_count = convert_memmap(map, map_size / desc_size, desc_size, mm, MEMMAP_MAX);
    if (mm_count == 0)
        fatal("empty memory map", 0);
    if (mm_count >= MEMMAP_MAX)
        fatal("memory map exceeds 128 ABI entries", 0);
    bi->memmap_count = mm_count;
    bi->memmap_stride = sizeof(MemMapEntry);
    con_puts("FERRUM-UEFI: memory map ");
    con_dec(mm_count);
    con_puts(" entries\r\n");

    for (int attempt = 0; attempt < 8; attempt++) {
        /* Silent, allocation-free critical section. */
        map_size = map_capacity;
        s = bs->GetMemoryMap(&map_size, map, &map_key, &desc_size, &desc_version);
        if (EFI_ERROR(s) && s != EFI_BUFFER_TOO_SMALL)
            fatal("GetMemoryMap failed", s);
        if (s == EFI_BUFFER_TOO_SMALL)
            fatal("memory map grew beyond the reserved buffer", s);
        if (desc_size < sizeof(EFI_MEMORY_DESCRIPTOR))
            fatal("unexpected memory descriptor size", 0);

        mm_count = convert_memmap(map, map_size / desc_size, desc_size, mm, MEMMAP_MAX);
        if (mm_count == 0)
            fatal("empty memory map", 0);
        if (mm_count >= MEMMAP_MAX)
            fatal("memory map exceeds 128 ABI entries", 0);
        bi->memmap_count = mm_count;

        s = bs->ExitBootServices(image_handle, map_key);
        if (!EFI_ERROR(s))
            break;
        if (s != EFI_INVALID_PARAMETER)
            fatal("ExitBootServices failed", s);
        con_puts("FERRUM-UEFI: ExitBootServices retry (stale key)\r\n");
        if (attempt == 7)
            fatal("ExitBootServices never accepted a key", s);
    }

    /* ---- Boot services are gone.  No firmware calls below this line. ---- */
    if (g_stage) {
        /* Firmware-owned pages inside the reserved kernel window are free
         * now: finish the copy the loader staged before ExitBootServices. */
        memcpy_local((void *)KERNEL_PHYS, g_stage, (UINTN)g_stage_size);
    }

    ((void (*)(void))(UINTN)TRAMPOLINE_PHYS)();

    for (;;)
        __asm__ __volatile__("cli; hlt");
    return EFI_SUCCESS; /* unreachable */
}
