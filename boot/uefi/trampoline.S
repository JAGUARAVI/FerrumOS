/* FerrumOS UEFI handoff trampoline (copied verbatim to physical 0x30000).
 *
 * The blob must be position independent: it executes from 0x30000 both
 * physically and virtually, so every reference here is an immediate or a
 * register move.  It switches CR3 to the identity page tables this loader
 * built, loads a stack below 4 GiB, and jumps to the flat kernel image at
 * 16 MiB (immediately above the 4..16 MiB Linux low user window).
 *
 * Assembled standalone and converted to a raw binary; loader.c copies the
 * bytes.  See trampoline_blob.S and tools/build_uefi.sh.
 */
    .intel_syntax noprefix
    .section .text
    .code64
    .global trampoline_start
    .global trampoline_end
trampoline_start:
    cli                         /* no firmware interrupts survive EBS      */
    cld                         /* ABI: direction flag clear               */

    mov     rdi, 0x7000         /* RDI = physical BootInfo                 */
    mov     rsp, 0x90000        /* scratch stack below 4 GiB               */

    /* Drop CR4.PGE so the CR3 load flushes even globally-cached entries. */
    mov     rax, cr4
    btr     rax, 7
    mov     cr4, rax

    mov     rax, cr3            /* (diagnostic; value is not used)         */
    mov     rax, 0x40000        /* PML4 of the identity map we built       */
    mov     cr3, rax            /* 0..4 GiB identity mapped with 2M pages  */

    mov     rax, 0x1000000      /* flat kernel entry, physical == virtual  */
    jmp     rax
trampoline_end:
