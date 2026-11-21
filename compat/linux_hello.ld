/*
 * Link a static Linux ELF whose first PT_LOAD is at 0x400000.
 *
 * The first load includes the ELF header and program header table
 * (FILEHDR PHDRS), so AT_PHDR = 0x400040 is actually mapped.  A loader that
 * merely puts .text at 0x400000 but leaves the headers at file offset 0 in a
 * separate, unmapped range produces a binary that runs only if it never reads
 * the auxiliary vector -- exactly the trap this fixture avoids.
 *
 * No PT_INTERP and no dynamic section: this is the simplest possible object
 * for kernel-side loader bring-up.
 */
ENTRY(_start)

PHDRS
{
    text PT_LOAD FILEHDR PHDRS FLAGS(5);
    data PT_LOAD FLAGS(6);
}

SECTIONS
{
    . = 0x400000 + SIZEOF_HEADERS;

    .text : {
        *(.text.start)
        *(.text .text.*)
    } :text

    .rodata : ALIGN(0x1000) {
        *(.rodata .rodata.*)
    } :text

    . = ALIGN(0x1000);

    .data : {
        *(.data .data.*)
    } :data

    .bss (NOLOAD) : {
        *(.bss .bss.*)
        *(COMMON)
    } :data

    /DISCARD/ : {
        *(.eh_frame .eh_frame_hdr)
        *(.note .note.*)
        *(.comment)
    }
}
