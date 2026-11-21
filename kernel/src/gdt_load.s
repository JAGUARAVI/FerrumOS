.intel_syntax noprefix
.section .text, "ax"
.global gdt_load
.type gdt_load, @function
/* void gdt_load(const GdtPointer *ptr) */
gdt_load:
    lgdt [rdi]
    /* Reload CS with the new kernel code selector. */
    push 0x08
    lea rax, [rip + 1f]
    push rax
    retfq
1:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    mov ss, ax
    ret
.size gdt_load, . - gdt_load
