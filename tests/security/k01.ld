/*
 * Minimal static Linux test image at 0x400000.
 *
 * FILEHDR PHDRS places the ELF header and program headers inside the first
 * PT_LOAD, so AT_PHDR points at mapped memory and the kernel's Linux ELF
 * validator accepts the image.  A zero-size .data segment is deliberately
 * avoided (a PT_LOAD at VA 0 confuses older loaders).
 */
ENTRY(_start)

PHDRS
{
    text PT_LOAD FILEHDR PHDRS FLAGS(5);
}

SECTIONS
{
    . = 0x400000 + SIZEOF_HEADERS;

    .text : {
        *(.text.start)
        *(.text .text.*)
        *(.rodata .rodata.*)
        *(.data .data.*)
        *(.got .got.*)
        *(.bss .bss.*)
        *(COMMON)
    } :text

    /DISCARD/ : {
        *(.eh_frame .eh_frame_hdr)
        *(.note .note.*)
        *(.comment)
    }
}
