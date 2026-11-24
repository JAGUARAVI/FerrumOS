/* FerrumOS user program link script.
 *
 * The kernel maps each PT_LOAD at its own p_vaddr. User programs are linked
 * inside the high user window (USER_BASE + 4 MiB) so absolute references in
 * the static ET_EXEC image remain valid without relocation.
 *
 * Since the security remediation the image is split into an R+X text/rodata
 * segment and an RW data/bss segment.  The kernel loader already applies
 * per-page NX/WRITE flags, so a stray write to code or a jump into data is
 * stopped by the page tables instead of relying on programmer discipline.
 * The segment boundary is page aligned so no page is both writable and
 * executable.
 */
ENTRY(_start)

PHDRS
{
    text PT_LOAD FLAGS(5);   /* R+X */
    data PT_LOAD FLAGS(6);   /* R+W */
    tls PT_TLS FLAGS(4);     /* static TLS init image, not a LOAD */
}

SECTIONS
{
    . = 0x0000010000400000;   /* USER_BASE (1 TiB) + 4 MiB */

    .text : {
        *(.text.start)
        *(.text .text.*)
        *(.ltext .ltext.*)
    } :text

    .rodata : {
        *(.rodata .rodata.*)
        *(.lrodata .lrodata.*)
        *(.data.rel.ro .data.rel.ro.*)
        *(.gcc_except_table .gcc_except_table.*)
    } :text

    /* Static TLS (x86_64 variant II).  The kernel allocates the runtime
     * block and points FS.base at its end; the linker computes @TPOFF from
     * p_memsz/p_align, so no section is mapped here. */
    .tdata : ALIGN(16) { *(.tdata .tdata.*) } :tls
    .tbss : ALIGN(16) { *(.tbss .tbss.*) } :tls

    .data : ALIGN(0x1000) {
        /* A program with no data would otherwise get an empty PT_LOAD at the
         * unaligned end of .rodata, which the ELF validator rejects.  Force a
         * byte at the page-aligned segment start. */
        BYTE(0)
        *(.data .data.*)
        *(.ldata .ldata.*)
        *(.got .got.*)
    } :data

    /* .bss follows .data directly.  It stays inside the same PT_LOAD so the
     * loader only ever needs to copy p_filesz bytes and then zero-fill to
     * p_memsz; there is no separate anonymous segment to create. */
    .bss : ALIGN(16) {
        *(.bss .bss.*)
        *(.lbss .lbss.*)
        *(COMMON)
    } :data

    /DISCARD/ : {
        *(.eh_frame .eh_frame.*)
        *(.eh_frame_hdr)
        *(.comment)
        *(.note .note.*)
        *(.interp)
        *(.dynamic)
        *(.dynsym)
        *(.dynstr)
        *(.gnu.hash)
        *(.hash)
        *(.rela .rela.*)
        *(.rel .rel.*)
        *(.debug .debug.*)
    }
}
