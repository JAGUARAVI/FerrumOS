ENTRY(_start)
SECTIONS
{
    . = 0x100000;
    __kernel_start = .;

    .text : ALIGN(4096) {
        KEEP(*(.text.entry))
        *(.text .text.*)
    }

    . = ALIGN(4096);
    .rodata : {
        *(.rodata .rodata.*)
    }

    . = ALIGN(4096);
    .data : {
        *(.data .data.*)
        *(.got .got.*)
    }

    . = ALIGN(4096);
    __bss_start = .;
    .bss (NOLOAD) : {
        *(.bss .bss.*)
        *(COMMON)
    }
    . = ALIGN(4096);
    __bss_end = .;

    __kernel_end = .;
    __stack_bottom = ALIGN(4096);
    __stack_top = __stack_bottom + 0x80000; /* 512 KiB boot stack */

    /* The Linux ABI maps virtual 4..16 MiB as user pages (ELF images linked
       at 0x400000).  The whole kernel image and boot stack must stay below
       that window; fail the build rather than triple-fault at runtime. */
    ASSERT(__stack_top <= 0x400000, "kernel + boot stack must fit below 4 MiB")

    /DISCARD/ : {
        *(.eh_frame .eh_frame_hdr)
        *(.gcc_except_table .gcc_except_table.*)
        *(.note .note.*)
        *(.comment)
        *(.rela.dyn .rela.plt)
        *(.plt .plt.*)
    }
}
