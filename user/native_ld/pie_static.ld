/* FerrumOS native static-PIE executable linker script.
 *
 * Same shape as pie.ld, but with no PT_INTERP: the kernel maps this ET_DYN at
 * USER_IMAGE_BASE (USER_BASE + 4 MiB) and applies its R_X86_64_RELATIVE
 * relocations before the first instruction.  This is the zero-loader-cost
 * dynamic path: no interpreter process, no extra syscalls.
 */
ENTRY(_start)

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
        *(.interp)
        *(.relro_padding)
        *(.debug .debug.*)
    }
}
