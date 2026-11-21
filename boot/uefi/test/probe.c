/* Verification kernel for the UEFI loader (test-only, not shipped).
 *
 * The stub kernel only proves control reached 0x1000000 and RDI held the right
 * magic.  This probe additionally validates every BootInfo field, that CR3
 * really points at the loader's tables, and that identity mapping resolves the
 * low handoff structures and the framebuffer to themselves.
 *
 * Build/run: boot/uefi/test/test_uefi.sh --probe
 */
#include "../bootinfo.h"

typedef unsigned char u8;
typedef unsigned short u16;
typedef unsigned int u32;
typedef unsigned long long u64;

static inline void outb(u16 port, u8 v)
{
    __asm__ __volatile__("outb %0, %1" : : "a"(v), "Nd"(port));
}

static inline u8 inb(u16 port)
{
    u8 v;
    __asm__ __volatile__("inb %1, %0" : "=a"(v) : "Nd"(port));
    return v;
}

static void ser_init(void)
{
    outb(0x3F9, 0x00);
    outb(0x3FB, 0x80);
    outb(0x3F8, 0x01);
    outb(0x3F9, 0x00);
    outb(0x3FB, 0x03);
    outb(0x3FA, 0xC7);
    outb(0x3FC, 0x0B);
}

static void ser_putc(char c)
{
    while ((inb(0x3FD) & 0x20) == 0)
        ;
    outb(0x3F8, (u8)c);
}

static void puts(const char *s)
{
    while (*s)
        ser_putc(*s++);
}

static void puthex(u64 v)
{
    static const char d[] = "0123456789abcdef";
    char b[19];
    b[0] = '0';
    b[1] = 'x';
    for (int i = 0; i < 16; i++)
        b[2 + i] = d[(v >> ((15 - i) * 4)) & 0xF];
    b[18] = 0;
    puts(b);
}

static void putdec(u64 v)
{
    char b[21];
    int i = 20;
    b[i] = 0;
    if (v == 0)
        b[--i] = '0';
    while (v) {
        b[--i] = (char)('0' + v % 10);
        v /= 10;
    }
    puts(&b[i]);
}

static u32 g_fail;

#define CHECK(cond, what) do {                                  \
        if (cond) { puts("PROBE ok   " what "\n"); }             \
        else { puts("PROBE FAIL " what "\n"); g_fail++; }        \
    } while (0)

static u64 read_cr3(void)
{
    u64 v;
    __asm__ __volatile__("mov %%cr3, %0" : "=r"(v));
    return v;
}

static u64 read_cr0(void)
{
    u64 v;
    __asm__ __volatile__("mov %%cr0, %0" : "=r"(v));
    return v;
}

/* Resolve a virtual address through 4-level tables.  Returns physical address
 * or ~0ULL when unmapped. */
static u64 translate(u64 cr3, u64 va)
{
    u64 *pml4 = (u64 *)(cr3 & ~0xFFFULL);
    u64 e = pml4[(va >> 39) & 0x1FF];
    if (!(e & 1))
        return ~0ULL;
    u64 *pdpt = (u64 *)(e & 0x000FFFFFFFFFF000ULL);
    e = pdpt[(va >> 30) & 0x1FF];
    if (!(e & 1))
        return ~0ULL;
    if (e & 0x80) /* 1 GiB page */
        return (e & 0x000FFFFFC0000000ULL) + (va & 0x3FFFFFFFULL);
    u64 *pd = (u64 *)(e & 0x000FFFFFFFFFF000ULL);
    e = pd[(va >> 21) & 0x1FF];
    if (!(e & 1))
        return ~0ULL;
    if (e & 0x80) /* 2 MiB page */
        return (e & 0x000FFFFFFFE00000ULL) + (va & 0x1FFFFFULL);
    u64 *pt = (u64 *)(e & 0x000FFFFFFFFFF000ULL);
    e = pt[(va >> 12) & 0x1FF];
    if (!(e & 1))
        return ~0ULL;
    return (e & 0x000FFFFFFFFFF000ULL) + (va & 0xFFFULL);
}

/* Recompute the checksum of the ACPI RSDP (v1 20-byte or v2 36-byte). */
static int rsdp_ok(u64 addr)
{
    const u8 *p = (const u8 *)addr;
    u8 sum = 0;
    /* The ACPI signature is the 8-byte string "RSD PTR " (with spaces). */
    static const char sig[8] = { 'R', 'S', 'D', ' ', 'P', 'T', 'R', ' ' };
    if (p[0] != sig[0] || p[1] != sig[1] || p[2] != sig[2] || p[3] != sig[3] ||
        p[4] != sig[4] || p[5] != sig[5] || p[6] != sig[6] || p[7] != sig[7])
        return 0;
    for (int i = 0; i < 20; i++)
        sum = (u8)(sum + p[i]);
    if (sum != 0)
        return 0;
    if (p[15] >= 2) {
        u32 len = *(const u32 *)(p + 20);
        u8 sum2 = 0;
        if (len < 36 || len > 4096)
            return 0;
        for (u32 i = 0; i < len; i++)
            sum2 = (u8)(sum2 + p[i]);
        if (sum2 != 0)
            return 0;
    }
    return 1;
}


__attribute__((noreturn)) void probe_main(BootInfo *bi)
{
    ser_init();
    puts("\nPROBE: FerrumOS boot ABI verifier\n");

    /* Header block. */
    puts("PROBE bootinfo=");
    puthex((u64)(unsigned long)bi);
    puts(" cr0=");
    puthex(read_cr0());
    puts(" cr3=");
    puthex(read_cr3());
    puts("\n");

    if (bi != (BootInfo *)0x7000) {
        puts("PROBE FAIL RDI is not 0x7000\n");
        g_fail++;
    } else {
        puts("PROBE ok   RDI == 0x7000\n");
    }

    CHECK(bi->magic == FERRUM_BOOTINFO_MAGIC, "magic 0x534F4D5552524546");
    CHECK(bi->boot_type == 2, "boot_type == 2 (UEFI)");
    CHECK(bi->version == 1, "version == 1");
    CHECK(bi->kernel_phys == 0x1000000, "kernel_phys == 0x1000000");
    CHECK(bi->kernel_size == 0x4000000, "kernel_size == 64 MiB");
    CHECK(bi->memmap_ptr == 0x8000, "memmap_ptr == 0x8000");
    CHECK(bi->memmap_stride == 24, "memmap_stride == 24");
    CHECK(bi->memmap_count >= 1 && bi->memmap_count <= 128, "memmap_count in 1..128");
    CHECK(bi->tsc_hz == 0, "tsc_hz == 0");
    CHECK(bi->reserved[0] == 0 && bi->reserved[1] == 0 && bi->reserved[2] == 0,
          "reserved[3] zero");

    /* CR3 and paging. */
    u64 cr3 = read_cr3();
    CHECK((cr3 & ~0xFFFULL) == 0x40000, "CR3 == 0x40000 (loader tables)");
    CHECK((read_cr0() & (1ULL << 31)) != 0, "CR0.PG set (long mode paging on)");

    {
        u64 *pml4 = (u64 *)0x40000;
        u64 *pdpt = (u64 *)0x41000;
        int ok_pdpt = 1;
        CHECK((pml4[0] & 1) && (pml4[0] & 2) && (pml4[0] & ~0xFFFULL) == 0x41000,
              "PML4[0] -> 0x41000 present+rw");
        for (int i = 0; i < 4; i++) {
            u64 e = pdpt[i];
            if (!(e & 1) || !(e & 2) || (e & ~0xFFFULL) != (u64)(0x42000 + i * 0x1000))
                ok_pdpt = 0;
        }
        CHECK(ok_pdpt, "PDPT[0..3] -> PDs 0x42000..0x45000 present+rw");
        CHECK((pml4[1] & 1) == 0, "PML4[1] unused (identity is only 0..4 GiB)");

        /* Each PD must be 512x2MiB, present+rw+PS, phys==index. */
        int pd_ok = 1;
        for (int i = 0; i < 4; i++) {
            u64 *pd = (u64 *)(u64)(0x42000 + i * 0x1000);
            for (int j = 0; j < 512; j++) {
                u64 e = pd[j];
                u64 want = ((u64)i << 30) | ((u64)j << 21);
                if (!(e & 1) || !(e & 2) || !(e & 0x80) || (e & ~0x1FFFFFULL) != want)
                    pd_ok = 0;
            }
        }
        CHECK(pd_ok, "4x PD identity-map 0..4 GiB with 2 MiB PS pages");
    }

    {
        static const u64 probes[] = {
            0x0, 0x7000, 0x8000, 0x30000, 0x40000, 0x90000,
            0x100000, 0x1FFFFF, 0x800000, 0x801000, 0x8FFFFF, 0x900000,
            0x1000000, 0x1100000, 0x1FFFFF0, 0x12345678ULL, 0xFEE00000ULL,
            0xFFFFFFFFULL
        };
        int ident_ok = 1;
        for (unsigned i = 0; i < sizeof(probes) / sizeof(probes[0]); i++) {
            u64 pa = translate(cr3, probes[i]);
            if (pa != probes[i])
                ident_ok = 0;
        }
        CHECK(ident_ok, "identity translation of handoff + low RAM + top-of-4GiB");

        /* Unmapped above 4 GiB unless the GOP buffer lives there. */
        if (bi->fb_present && bi->fb_addr >= 0x100000000ULL) {
            u64 pa = translate(cr3, bi->fb_addr);
            CHECK(pa == bi->fb_addr, "framebuffer above 4 GiB mapped");
        } else {
            CHECK(translate(cr3, 0x100000000ULL) == ~0ULL,
                  "0x100000000 unmapped (no leak above 4 GiB)");
        }
    }

    /* Memory map. */
    {
        MemMapEntry *mm = (MemMapEntry *)bi->memmap_ptr;
        int kernel_covered = 0;
        int sane = 1;
        u32 usable = 0;
        for (u32 i = 0; i < bi->memmap_count; i++) {
            if ((mm[i].base & 0xFFF) != 0 || (mm[i].len & 0xFFF) != 0)
                sane = 0;
            if (mm[i].type < 1 || mm[i].type > 5)
                sane = 0;
            if (mm[i].len == 0)
                sane = 0;
            if (mm[i].base < 0x1000000 + 0x4000000 && mm[i].base + mm[i].len > 0x1000000) {
                /* The kernel window must not be advertised as usable. */
                if (mm[i].type == 1)
                    kernel_covered = -1;
                else
                    kernel_covered = 1;
            }
            if (mm[i].type == 1)
                usable++;
        }
        CHECK(sane, "memmap entries aligned, non-empty, typed 1..5");
        CHECK(usable > 0, "memmap contains usable RAM");
        CHECK(kernel_covered != 0, "kernel window described in the map");
        CHECK(kernel_covered != -1, "kernel window is not advertised as usable");

        puts("PROBE memmap entries=");
        putdec(bi->memmap_count);
        puts(" usable=");
        putdec(usable);
        puts("\n");
        for (u32 i = 0; i < bi->memmap_count && i < 8; i++) {
            puts("PROBE   base=");
            puthex(mm[i].base);
            puts(" len=");
            puthex(mm[i].len);
            puts(" type=");
            putdec(mm[i].type);
            puts("\n");
        }
    }

    /* Framebuffer. */
    if (bi->fb_present) {
        CHECK(bi->fb_bpp == 32, "fb_bpp == 32");
        CHECK(bi->fb_width > 0 && bi->fb_height > 0, "fb_width/height nonzero");
        CHECK(bi->fb_pitch >= bi->fb_width * 4, "fb_pitch >= width*4");
        CHECK(bi->fb_addr != 0, "fb_addr nonzero");
        CHECK(bi->fb_red_mask != 0 && bi->fb_green_mask != 0 && bi->fb_blue_mask != 0,
              "fb channel masks nonzero");
        CHECK((bi->fb_red_mask & bi->fb_green_mask) == 0 &&
              (bi->fb_red_mask & bi->fb_blue_mask) == 0 &&
              (bi->fb_green_mask & bi->fb_blue_mask) == 0,
              "fb masks disjoint");
        CHECK(translate(read_cr3(), bi->fb_addr) == bi->fb_addr,
              "framebuffer identity-mapped");

        /* Write/readback a short scanline so a bogus base or pitch cannot pass.
         * Skip the far end of very large buffers to stay fast on QEMU. */
        if (bi->fb_pitch != 0) {
            volatile u32 *row0 = (volatile u32 *)(unsigned long)bi->fb_addr;
            volatile u32 *last = (volatile u32 *)(unsigned long)
                (bi->fb_addr + (u64)(bi->fb_height - 1) * bi->fb_pitch);
            u32 saved0 = row0[0];
            u32 savedl = last[0];
            row0[0] = 0xA5C30000u | (bi->fb_blue_mask & 0xFFu);
            last[0] = 0x5A3C0000u | (bi->fb_red_mask & 0xFFu);
            int rd = (row0[0] == (0xA5C30000u | (bi->fb_blue_mask & 0xFFu))) &&
                     (last[0] == (0x5A3C0000u | (bi->fb_red_mask & 0xFFu)));
            CHECK(rd, "framebuffer read/write (first and last scanline)");
            row0[0] = saved0;
            last[0] = savedl;
        }
        puts("PROBE fb ");
        putdec(bi->fb_width);
        puts("x");
        putdec(bi->fb_height);
        puts(" pitch ");
        putdec(bi->fb_pitch);
        puts(" addr ");
        puthex(bi->fb_addr);
        puts(" masks ");
        puthex(((u64)bi->fb_red_mask << 32) | bi->fb_green_mask);
        puts(" ");
        puthex(bi->fb_blue_mask);
        puts("\n");
    } else {
        puts("PROBE ok   fb_present == 0 (no GOP)\n");
    }

    /* RSDP. */
    if (bi->rsdp != 0) {
        int ok = ((bi->rsdp & 0xFFFFF) < 0x100000) ? rsdp_ok(bi->rsdp) : 1;
        CHECK(ok, "RSDP signature + checksum");
        if (!ok) {
            const u8 *q = (const u8 *)(unsigned long)bi->rsdp;
            puts("PROBE rsdp bytes:");
            for (int i = 0; i < 36; i++) {
                const char hx[] = "0123456789abcdef";
                ser_putc(' ');
                ser_putc(hx[q[i] >> 4]);
                ser_putc(hx[q[i] & 15]);
            }
            puts("\n");
        }
        puts("PROBE rsdp=");
        puthex(bi->rsdp);
        puts("\n");
    } else {
        puts("PROBE ok   rsdp == 0 (none reported)\n");
    }

    /* The trampoline must have cleared IF and DF. */
    {
        u64 flags;
        __asm__ __volatile__("pushfq; pop %0" : "=r"(flags));
        CHECK((flags & (1ULL << 9)) == 0, "IF cleared");
        CHECK((flags & (1ULL << 10)) == 0, "DF cleared");
    }

    if (g_fail == 0) {
        puts("PROBE RESULT: PASS (all checks)\nPROBE-HALT\n");
    } else {
        puts("PROBE RESULT: FAIL count=");
        putdec(g_fail);
        puts("\nPROBE-HALT\n");
    }
    for (;;)
        __asm__ __volatile__("cli; hlt");
}
