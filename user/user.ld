/* FerrumOS user program link script.
 *
 * The kernel maps each PT_LOAD at its own p_vaddr. User programs are linked
 * inside the high user window (USER_BASE + 4 MiB) so absolute references in
 * the static ET_EXEC image remain valid without relocation.
 *
 * Everything (text, rodata, data, bss) is emitted as ONE PT_LOAD segment.  A single segment keeps the
 * smallest possible loader contract: one copy from file, zero up to memsz.
 */
ENTRY(_start)

PHDRS
{
    image PT_LOAD FLAGS(7);   /* R+X+W: one flat image, no split segments */
}

SECTIONS
{
    . = 0x0000010000400000;   /* USER_BASE (1 TiB) + 4 MiB */

    .text : {
        *(.text.start)
        *(.text .text.*)
        *(.ltext .ltext.*)
        *(.rodata .rodata.*)
        *(.lrodata .lrodata.*)
        *(.data.rel.ro .data.rel.ro.*)
        *(.gcc_except_table .gcc_except_table.*)
    } :image

    .data : ALIGN(16) {
        *(.data .data.*)
        *(.ldata .ldata.*)
        *(.got .got.*)
    } :image

    /* .bss follows .data directly.  It stays inside the same PT_LOAD so the
     * loader only ever needs to copy p_filesz bytes and then zero-fill to
     * p_memsz; there is no separate anonymous segment to create. */
    .bss : ALIGN(16) {
        *(.bss .bss.*)
        *(.lbss .lbss.*)
        *(COMMON)
    } :image

    /DISCARD/ : {
        *(.eh_frame .eh_frame.*)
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
    }
}
