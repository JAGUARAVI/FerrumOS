/* Minimal 64-bit stub kernel used to validate both bootloaders.
 * Linked at 0x100000. Prints the BootInfo magic to COM1 and halts.
 */
.intel_syntax noprefix
.section .text.entry, "ax"
.global _start
_start:
    cli
    cld
    mov r15, rdi
    movabs rsp, 0x90000

    /* COM1: 115200 8N1, FIFO on */
    mov dx, 0x3f9
    xor al, al
    out dx, al
    mov dx, 0x3fb
    mov al, 0x80
    out dx, al
    mov dx, 0x3f8
    mov al, 1
    out dx, al
    mov dx, 0x3f9
    xor al, al
    out dx, al
    mov dx, 0x3fb
    mov al, 3
    out dx, al
    mov dx, 0x3fa
    mov al, 0xC7
    out dx, al
    mov dx, 0x3fc
    mov al, 0x0B
    out dx, al

    lea rsi, [rip + msg_stub]
    call puts

    /* magic */
    mov rax, [r15]
    call puthex
    lea rsi, [rip + msg_magic]
    call puts

    movabs rax, 0x534F4D5552524546
    cmp qword ptr [r15], rax
    jne bad
    lea rsi, [rip + msg_ok]
    call puts
    jmp halt
bad:
    lea rsi, [rip + msg_bad]
    call puts
halt:
    cli
1:  hlt
    jmp 1b

/* rsi = NUL-terminated string */
puts:
    lodsb
    test al, al
    jz 2f
    mov dx, 0x3f8
    out dx, al
    jmp puts
2:  ret

/* rax = value */
puthex:
    lea rbx, [rip + hexbuf]
    mov rcx, 16
1:  mov rdx, rax
    and rdx, 0xf
    cmp dl, 10
    jb 2f
    add dl, 'a' - 10
    jmp 3f
2:  add dl, '0'
3:  mov [rbx + rcx - 1], dl
    shr rax, 4
    dec rcx
    jnz 1b
    lea rsi, [rip + hexbuf]
    call puts
    ret

.section .rodata
msg_stub:  .asciz "STUB bootinfo=0x"
msg_magic: .asciz "\nSTUB magic "
msg_ok:    .asciz "OK\nSTUB-HALT\n"
msg_bad:   .asciz "BAD\nSTUB-HALT\n"

.section .bss
.align 16
hexbuf: .skip 17
