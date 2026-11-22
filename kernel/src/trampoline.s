/* 16-bit real-mode -> 32-bit protected -> 64-bit long-mode AP trampoline.
 *
 * The kernel copies this blob to physical 0x8000 (SIPI vector 0x08) and fills
 * a parameter/GDT block at 0x8e00/0x8f00.  Both blocks are inside the first
 * MiB, which the PMM permanently reserves and the kernel identity-maps.
 *
 * Absolute addresses are hard-coded because a real-mode AP has no relocation
 * information: CS:IP = 0x0800:0000 after the STARTUP IPI, DS=ES=SS=0, and the
 * blob is position-dependent at 0x8000.
 *
 * Parameter block (physical 0x8f00):
 *   0x8f00 u64 kernel PML4 physical address
 *   0x8f08 u64 initial RSP (16-byte aligned)
 *   0x8f10 u64 ap_main entry point (Rust, identity mapped)
 *   0x8f18 u64 CPU index in the kernel's per-CPU table
 * GDT block (physical 0x8e00): pseudo-descriptor + 5 descriptors.
 */

.intel_syntax noprefix
.code16
.section .text, "ax"

.global ap_trampoline_start
ap_trampoline_start:
    cli
    cld
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov sp, 0x7000

    /* Fast A20 through port 0x92.  Bit 0 is the fast-reset bit; always clear
       it when writing. */
    in al, 0x92
    or al, 0x02
    and al, 0xfe
    out 0x92, al

    /* Load the temporary GDT at 0x8e00.  In 16-bit mode LGDT reads a 24-bit
       base, which is enough for low memory. */
    lgdt [0x8e00]

    mov eax, cr0
    or eax, 0x00000001
    mov cr0, eax

    /* Far jump into the flat 32-bit code selector (0x08).  Raw bytes keep
       the operand size explicit: EA offset16 selector16. */
    .byte 0xea
    .word 0x8000 + (ap_pm32 - ap_trampoline_start)
    .word 0x08

.code32
ap_pm32:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    mov ss, ax

    /* PAE must be on before loading a PML4 into CR3. */
    mov eax, cr4
    or eax, 0x00000020
    mov cr4, eax

    mov eax, dword ptr [0x8f00]
    mov cr3, eax

    /* EFER.LME | EFER.NXE.  The BSP's kernel page tables need NX. */
    mov ecx, 0xc0000080
    rdmsr
    or eax, 0x00000900
    wrmsr

    /* CR0.PG | CR0.PE | CR0.WP.  Setting PG with LME active enters long
       mode; the next jump must target a 64-bit code descriptor. */
    mov eax, cr0
    or eax, 0x80010001
    mov cr0, eax

    .byte 0xea
    .long 0x8000 + (ap_lm64 - ap_trampoline_start)
    .word 0x18

.code64
ap_lm64:
    mov ax, 0x20
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    mov ss, ax

    mov rsp, qword ptr [0x8f08]
    mov rax, qword ptr [0x8f10]
    mov rdi, qword ptr [0x8f18]
    xor ebp, ebp
    jmp rax

.global ap_trampoline_end
ap_trampoline_end:
