/* FerrumOS native shared object linker script.
 *
 * Native shared objects are ET_DYN images linked at virtual address 0 with a
 * deliberately simple shape that the ring-3 loader maps without splitting a
 * page between incompatible permissions:
 *
 *   LOAD 0  R+X  ELF header + program headers + .text + .rodata
 *   LOAD 1  R+W  relocated data, GOT, dynamic metadata, .bss
 *
 * Segment boundaries are page aligned, so the loader can map the text
 * MAP_SHARED|PROT_EXEC (through the page cache, no copy) and the data
 * MAP_PRIVATE|PROT_WRITE with one SYS_MMAP_FD each.  There is no PT_INTERP:
 * shared objects are only ever mapped by /bin/ld-ferrum.
 */
PHDRS
{
    text PT_LOAD FILEHDR PHDRS FLAGS(5);
    data PT_LOAD FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(6);
    tls PT_TLS FLAGS(4);
}

SECTIONS
{
    . = SIZEOF_HEADERS;

    .text : {
        *(.text.start)
        *(.text .text.*)
        *(.ltext .ltext.*)
        /* The linker emits .plt as an orphan; it must stay executable. */
        *(.plt .plt.*)
        *(.iplt)
    } :text

    .rodata : {
        *(.rodata .rodata.*)
        *(.lrodata .lrodata.*)
        *(.gcc_except_table .gcc_except_table.*)
    } :text

    /* TLS is parsed but rejected by this milestone's loader; keeping the
     * segment here makes a TLS-using library fail validation clearly instead
     * of silently losing its initialisation image. */
    .tdata : ALIGN(16) { *(.tdata .tdata.*) } :tls
    .tbss : ALIGN(16) { *(.tbss .tbss.*) } :tls

    . = ALIGN(0x1000);

    .data : ALIGN(0x1000) {
        BYTE(0)
        *(.data.rel.ro .data.rel.ro.*)
        *(.data .data.*)
        *(.ldata .ldata.*)
        *(.got .got.*)
        *(.got.plt .got.plt.*)
    } :data

    .bss : ALIGN(16) {
        *(.bss .bss.*)
        *(.lbss .lbss.*)
        *(COMMON)
    } :data

    .dynamic : { *(.dynamic) } :data :dynamic
    .dynsym : { *(.dynsym) } :data
    .dynstr : { *(.dynstr) } :data
    .hash : { *(.hash) } :data
    .gnu.hash : { *(.gnu.hash) } :data
    /* Keep .rela.plt in its own output section *before* the catch-all
     * .rela.* so DT_RELASZ excludes the PLT slots and lazy binding can leave
     * them untouched. */
    .rela.plt : { *(.rela.plt) } :data
    .rela.dyn : { *(.rela.dyn) *(.rela.*) } :data

    /DISCARD/ : {
        *(.eh_frame .eh_frame.*)
        *(.eh_frame_hdr)
        *(.comment)
        *(.note .note.*)
        *(.gnu.version .gnu.version.*)
        *(.gnu.version_r)
        *(.gnu.version_d)
        *(.interp)
        *(.relro_padding)
        *(.debug .debug.*)
    }
}
