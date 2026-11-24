/* FerrumOS native dynamically linked executable linker script.
 *
 * ET_DYN linked at 0; the kernel maps it at USER_DYN_BASE (USER_BASE + 8 MiB)
 * and /bin/ld-ferrum relocates it.  Layout:
 *
 *   LOAD 0  R+X  ELF header + program headers + .interp + .text + .rodata
 *   LOAD 1  R+W  .data.rel.ro + .data + .got + dynamic metadata + .bss
 *
 * All relocation targets are in the R+W LOAD, so the loader never weakens
 * W^X.  The ELF header is inside the first LOAD, which makes AT_PHDR valid;
 * the loader also receives the mapped phdr address in the kernel handoff.
 */
ENTRY(_start)

PHDRS
{
    interp PT_INTERP;
    text PT_LOAD FILEHDR PHDRS FLAGS(5);
    data PT_LOAD FLAGS(6);
    dynamic PT_DYNAMIC FLAGS(6);
    tls PT_TLS FLAGS(4);
}

SECTIONS
{
    . = SIZEOF_HEADERS;
    .interp : { *(.interp) } :text :interp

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
        *(.relro_padding)
        *(.debug .debug.*)
    }
}
