/* FerrumOS BIOS stage1 - 512-byte MBR.
 * Loads stage2 (64 sectors) from LBA 1 to 0x0000:0x8000 and jumps to 0x8010.
 * Partition table + 0x55AA are patched by tools/mkdisk.py.
 */
.code16
.intel_syntax noprefix
.section .text
.global _start
_start:
    cli
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x7c00
    cli
    mov [drive], dl

    /* Require int13h extensions */
    mov ah, 0x41
    mov bx, 0x55aa
    mov dl, [drive]
    int 0x13
    jc fail
    cmp bx, 0xaa55
    jne fail

    /* Read 64 sectors from LBA 1 to 0x8000 */
    mov word ptr [dap + 2], 64
    mov word ptr [dap + 4], 0x8000
    mov word ptr [dap + 6], 0
    mov dword ptr [dap + 8], 1
    mov dword ptr [dap + 12], 0
    mov si, offset dap
    mov ah, 0x42
    mov dl, [drive]
    int 0x13
    jc fail

    ljmp 0x0000, 0x8000

fail:
    mov si, offset emsg
1:  lodsb
    test al, al
    jz 2f
    mov ah, 0x0e
    mov bx, 0x0007
    int 0x10
    jmp 1b
2:  cli
    hlt
    jmp 2b

emsg: .asciz "FerrumOS: disk read failed\r\n"

.align 4
dap:
    .byte 0x10, 0
    .word 64
    .word 0x8000
    .word 0
    .quad 1

drive: .byte 0

.org 446
.space 64, 0
.word 0xAA55
