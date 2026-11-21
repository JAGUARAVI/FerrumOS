ENTRY(_start)
SECTIONS
{
    /* The kernel lives immediately above the 4..16 MiB physical window that
       Linux tasks use for low user ELF images.  Both loaders jump to this
       physical address (the kernel is identity mapped, so virtual == physical
       at boot and in every Linux task's supervisor identity map). */
    . = 0x01000000;
    __kernel_start = .;
    __text_start = .;

    .text : ALIGN(4096) {
        KEEP(*(.text.entry))
        *(.text .text.*)
    }
    __text_end = .;

    . = ALIGN(4096);
    __rodata_start = .;
    .rodata : {
        *(.rodata .rodata.*)
    }
    __rodata_end = .;

    . = ALIGN(4096);
    __data_start = .;
    .data : {
        *(.data .data.*)
        *(.got .got.*)
    }
    __data_end = .;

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

    /* The kernel image + boot stack may grow to 64 MiB above the 16 MiB base
       (ending at 80 MiB).  Physical 4..16 MiB is the Linux low user window and
       must never contain kernel bytes; physical 16..80 MiB is reserved by the
       PMM so nothing else is handed out there.  Fail the link rather than
       triple-fault or silently overlap the Linux window at runtime. */
    ASSERT(__kernel_start == 0x01000000, "kernel base must be 16 MiB")
    ASSERT(__kernel_end >= __kernel_start, "kernel is empty")
    ASSERT(__stack_top <= __kernel_start + 0x04000000,
           "kernel image + boot stack exceed the 64 MiB growth bound")

    /DISCARD/ : {
        *(.eh_frame .eh_frame_hdr)
        *(.gcc_except_table .gcc_except_table.*)
        *(.note .note.*)
        *(.comment)
        *(.rela.dyn .rela.plt)
        *(.plt .plt.*)
    }
}
