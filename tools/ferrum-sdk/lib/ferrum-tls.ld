/* FerrumOS native SDK static link script (no TLS).
 *
 * This is the SDK counterpart of `user/user.ld`: it keeps the historical
 * static ET_EXEC layout the kernel loader expects, and adds the startup
 * array sections (`preinit_array`/`init_array`/`fini_array`) that a hosted
 * C/C++ runtime needs for static constructors and `__cxa_atexit`.
 *
 * Contract (kernel/src/user.rs, kernel/src/elf.rs, user/validate.sh):
 *   - ET_EXEC loaded at USER_BASE + 4 MiB = 0x0000_0100_0040_0000;
 *   - exactly two PT_LOADs, R+X text/rodata and R+W data/bss, both page
 *     aligned in file offset and virtual address;
 *   - no PT_INTERP, no PT_DYNAMIC, hence no DT_NEEDED and no dynamic loader.
 *
 * `ENTRY(_start)` resolves to the first byte of the image because
 * `.text.start` (the crt0 stub) is placed first: the validator requires
 * `e_entry == 0x10000400000`.
 *
 * `ferrum-tls.ld` is the same script plus a PT_TLS program header; the
 * compiler wrapper selects it when at least one input object defines
 * `.tdata`/`.tbss`.  Keeping them separate means a program with no TLS
 * emits no TLS header at all, instead of an empty one.
 */
ENTRY(_start)

PHDRS
{
    text PT_LOAD FLAGS(5);   /* R+X */
    data PT_LOAD FLAGS(6);   /* R+W */
    tls  PT_TLS  FLAGS(4);   /* static TLS initialisation image, not a LOAD */
}

SECTIONS
{
    . = 0x0000010000400000;  /* USER_BASE (1 TiB) + 4 MiB */

    .text : {
        *(.text.start)
        *(.text .text.*)
        *(.ltext .ltext.*)
    } :text

    /* DWARF call-frame information for the C++ exception unwinder.
     * `_Unwind_RaiseException` walks it at run time via __gxx_personality_v0.
     * `.eh_frame` is SHT_X86_64_UNWIND, which a wildcard inside `.rodata`
     * does not reliably capture, so it has its own output section; the
     * runtime registers the range with __register_frame at startup (there is
     * no AT_PHDR in this static ET_EXEC for libunwind to scan). */
    .eh_frame : {
        __eh_frame_start = .;
        KEEP(*(.eh_frame))
        KEEP(*(.eh_frame.*))
        __eh_frame_end = .;
    } :text

    /* libunwind's bare-metal static configuration looks the EH table up by
     * these symbols instead of dl_iterate_phdr (which needs AT_PHDR, absent
     * for a static ET_EXEC at this base).  No .eh_frame_hdr index is built,
     * so the unwinder does a bounded linear scan of .eh_frame. */
    __eh_frame_hdr_start = 0;
    __eh_frame_hdr_end = 0;

    /* Read-only data shares the executable segment: the kernel maps each
     * PT_LOAD with one permission set and the native image contract has no
     * third "R only" segment. */
    .rodata : {
        *(.rodata .rodata.*)
        *(.lrodata .lrodata.*)
        *(.data.rel.ro .data.rel.ro.*)
        *(.gcc_except_table .gcc_except_table.*)
        /* Positive evidence that the SDK syscall stubs are linked.  KEEP is
         * required because nothing references the marker by name. */
        KEEP(*(.ferrum_abi_marker))
    } :text

    /* Static TLS (x86_64 variant II).  The kernel allocates the runtime
     * block and points FS.base at its end, so nothing here is mapped as a
     * LOAD.  This script is selected only when a translation unit defines
     * TLS variables; `ferrum.ld` is used otherwise so no empty PT_TLS is
     * emitted. */
    .tdata : ALIGN(16) { *(.tdata .tdata.*) } :tls
    .tbss  : ALIGN(16) { *(.tbss .tbss.*) } :tls

    /* The RW segment must begin on a page boundary: the native loader maps
     * one page per segment and user/validate.sh rejects a segment whose
     * vaddr or file offset is not page aligned.  `ALIGN` in a section
     * address is not enough with lld, so move the location counter here. */
    . = ALIGN(0x1000);

    /* Startup arrays.  lld sorts `.init_array.NNNNN` by priority when
     * SORT_BY_INIT_PRIORITY is used; KEEP stops --gc-sections from dropping
     * constructors that nothing references by name. */
    .preinit_array : {
        PROVIDE_HIDDEN(__preinit_array_start = .);
        KEEP(*(.preinit_array))
        PROVIDE_HIDDEN(__preinit_array_end = .);
    } :data

    .init_array : {
        PROVIDE_HIDDEN(__init_array_start = .);
        KEEP(*(SORT_BY_INIT_PRIORITY(.init_array.*)))
        KEEP(*(.init_array))
        PROVIDE_HIDDEN(__init_array_end = .);
    } :data

    .fini_array : {
        PROVIDE_HIDDEN(__fini_array_start = .);
        KEEP(*(SORT_BY_INIT_PRIORITY(.fini_array.*)))
        KEEP(*(.fini_array))
        PROVIDE_HIDDEN(__fini_array_end = .);
    } :data

    .data : {
        /* Force a byte so a program with no initialised data still has a
         * non-empty RW PT_LOAD at the page-aligned segment start. */
        BYTE(0)
        *(.data .data.*)
        *(.ldata .ldata.*)
        *(.got .got.*)
        *(.got.plt .got.plt.*)
    } :data

    /* .bss stays inside the same PT_LOAD: the loader copies p_filesz and
     * zero-fills p_memsz, so no extra anonymous segment is needed. */
    .bss : ALIGN(16) {
        *(.bss .bss.*)
        *(.lbss .lbss.*)
        *(COMMON)
    } :data

    /* Anything dynamic or unwind-related is rejected by design.  Discarding
     * these sections is the second line of defence after the wrapper flags;
     * `elfguard.py` checks the produced file. */
    /DISCARD/ : {
        *(.eh_frame_hdr)
        *(.comment)
        *(.note .note.*)
        *(.interp)
        *(.dynamic)
        *(.dynsym)
        *(.dynstr)
        *(.gnu.hash)
        *(.hash)
        *(.rela .rela.*)
        *(.rel .rel.*)
        *(.debug .debug.*)
        *(.gnu_debuglink)
    }
}
