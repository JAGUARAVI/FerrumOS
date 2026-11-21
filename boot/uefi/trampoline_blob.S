/* Embeds the assembled trampoline blob into the loader image. */
    .section .rodata
    .balign 16
    .global trampoline_blob
    .global trampoline_blob_end
trampoline_blob:
    .incbin "trampoline.bin"
trampoline_blob_end:
