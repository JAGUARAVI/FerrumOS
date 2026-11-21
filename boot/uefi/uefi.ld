/* Linker script for the FerrumOS UEFI application (PE32+).
 *
 * lld-link needs sections that are page-aligned with the header at RVA 0.
 * The image is fully position independent at the source level; lld emits a
 * .reloc directory so firmware may load it at any base.
 */
ENTRY(efi_main)
SECTIONS
{
    . = 0;
    .header : {
        *(.header)
    }
    . = ALIGN(4096);
    .text : {
        *(.text .text.*)
    }
    . = ALIGN(4096);
    .rodata : {
        *(.rodata .rodata.*)
    }
    . = ALIGN(4096);
    .data : {
        *(.data .data.*)
    }
    . = ALIGN(4096);
    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    }
    . = ALIGN(4096);
    /DISCARD/ : {
        *(.comment)
        *(.note*)
        *(.eh_frame*)
        *(.drectve)
    }
}
