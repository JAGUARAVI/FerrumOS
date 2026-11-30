/* FerrumOS kexec trampoline.
 *
 * This blob is copied verbatim to KEXEC_STAGE_PHYS (48 MiB) before the
 * handover.  It is position independent: every memory reference is either a
 * register or an offset from the parameter block passed in RDI.
 *
 * The parameter block (`KexecParams` in kexec.rs) is:
 *   0   u64  temporary CR3 (identity 0..1 GiB, supervisor RW)
 *   8   u64  temporary stack top (inside the staging area)
 *   16  u8[16] GDTR (10 meaningful bytes)
 *   32  u8[16] IDTR (10 meaningful bytes)
 *   48  u64  source (staged contiguous kernel image)
 *   56  u64  destination (KERNEL_PHYS_BASE)
 *   64  u64  byte count
 *   72  u64  staged BootInfo pointer
 *   80  u64  entry point
 *
 * The new image is copied over the running kernel only after CR3, GDT, IDT and
 * RSP no longer depend on the old image.  A fault before the new kernel loads
 * its own IDT halts instead of recursing through a stale table.
 */
.intel_syntax noprefix
.section .text.kexec, "ax"
.global __kexec_blob_start
.global __kexec_blob_end
.global __kexec_fault

__kexec_blob_start:
    cli
    cld
    mov rbx, rdi

    /* Clear PCID and PGE so the CR3 load also discards stale global
       translations.  Both bits are re-enabled by the new kernel's vmm::init. */
    mov rax, cr3
    and rax, 0xfffffffffffff000
    mov cr3, rax
    mov rax, cr4
    and rax, ~(1 << 17)
    and rax, ~(1 << 7)
    mov cr4, rax

    mov rax, [rbx + 0]
    mov cr3, rax

    mov rsp, [rbx + 8]
    and rsp, -16

    lgdt [rbx + 16]
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax

    lidt [rbx + 32]

    mov rsi, [rbx + 48]
    mov rdi, [rbx + 56]
    mov rcx, [rbx + 64]
    rep movsb
    mfence

    mov rdi, [rbx + 72]
    mov rax, [rbx + 80]
    jmp rax

__kexec_fault:
    cli
1:  hlt
    jmp 1b

__kexec_blob_end:
