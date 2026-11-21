/* FerrumOS BIOS stage2.
 *
 * Loaded at 0x8010 by stage1 (LBA 1..64). Responsibilities:
 *   - serial console for diagnostics
 *   - A20 enable
 *   - E820 memory map -> 0x6800
 *   - load flat kernel (header at 0x9F00) to 0x1000000 (16 MiB) using
 *     protected-mode copies
 *   - VBE linear framebuffer setup (32bpp), fallback VGA text
 *   - ACPI RSDP discovery
 *   - BootInfo at 0x6000
 *   - identity page tables (0..4 GiB, 2 MiB pages), enter long mode
 *   - jump to 0x1000000 with RDI=0x6000
 *
 * The kernel sits immediately above the 4..16 MiB physical window that Linux
 * tasks use for low user ELF images; stage2 never writes into that window.
 *
 * The kernel header (patched at stage2 offset 0x1F00 i.e. 0x9F00):
 *   u32 magic 'KERN', u32 kernel_lba, u32 kernel_sectors,
 *   u32 load_addr=0x1000000, u32 reserved[4]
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
    mov [boot_drive], dl

    call serial_init
    mov si, offset msg_s2
    call puts

    call enable_a20
    call do_e820
    mov si, offset msg_e820
    call puts
    mov ax, [mm_count]
    call puthex16
    call putnl

    xor ax, ax
    mov ds, ax
    mov es, ax

    call scan_rsdp
    mov [rsdp_phys], eax
    test eax, eax
    jz 1f
    mov si, offset msg_acpi
    call puts
    call puthex32
    call putnl
1:
    call load_kernel
    mov si, offset msg_kern
    call puts

    call setup_vbe
    /* after VBE, only serial output */
    cmp word ptr [fb_present], 0
    je 2f
    mov si, offset msg_vbe
    call puts
    mov eax, [fb_addr]
    call puthex32
    call putnl
    jmp 3f
2:  mov si, offset msg_vgafail
    call puts
3:
    call build_bootinfo
    call build_pagetables
    mov si, offset msg_lm
    call puts
    call enter_long_mode
    /* not reached */
    cli
    hlt
    jmp $

/* ------------------------------------------------------------------ */
/* serial                                                             */
/* ------------------------------------------------------------------ */
serial_init:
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
    mov al, 0xc7
    out dx, al
    mov dx, 0x3fc
    mov al, 0x0b
    out dx, al
    ret

putc:
    push ax
    push dx
    mov ah, al
1:  mov dx, 0x3fd
    in al, dx
    test al, 0x20
    jz 1b
    mov dx, 0x3f8
    mov al, ah
    out dx, al
    pop dx
    pop ax
    ret

puts:
    push ax
1:  lodsb
    test al, al
    jz 2f
    call putc
    jmp 1b
2:  pop ax
    ret

putnl:
    mov al, 13
    call putc
    mov al, 10
    call putc
    ret

puthex16:
    push ax
    mov al, ah
    call puthex8
    pop ax
puthex8:
    push ax
    shr al, 4
    call nibble
    pop ax
    push ax
    call nibble
    pop ax
    ret
nibble:
    and al, 0x0f
    cmp al, 10
    jb 1f
    add al, 'a' - 10
    jmp 2f
1:  add al, '0'
2:  call putc
    ret

puthex32:
    push eax
    shr eax, 16
    call puthex16
    pop eax
    call puthex16
    ret

/* ------------------------------------------------------------------ */
/* A20                                                                */
/* ------------------------------------------------------------------ */
enable_a20:
    in al, 0x92
    or al, 2
    and al, 0xfe
    out 0x92, al
    ret

/* ------------------------------------------------------------------ */
/* E820                                                               */
/* ------------------------------------------------------------------ */
do_e820:
    xor ebx, ebx
    mov di, 0x6800
    xor bp, bp
1:
    mov eax, 0xe820
    mov edx, 0x534d4150
    mov ecx, 24
    mov dword ptr es:[di + 20], 0
    int 0x15
    cli
    jc 3f
    cmp eax, 0x534d4150
    jne 3f
    cmp ecx, 20
    jb 2f
    inc bp
    add di, 24
2:
    test ebx, ebx
    jz 3f
    cmp bp, 128
    jae 3f
    jmp 1b
3:
    mov [mm_count], bp
    ret

/* ------------------------------------------------------------------ */
/* ACPI RSDP scan                                                     */
/* ------------------------------------------------------------------ */
scan_rsdp:
    /* Search the EBDA (1 KiB) and the top of conventional memory for an
       ACPI RSDP. Real-mode segment limits are enforced by KVM/real CPUs, so
       every access above 64 KiB uses a segment:offset pair. */
    mov ax, [0x040e]
    test ax, ax
    jz 1f
    mov dx, ax
    xor si, si
    mov cx, 0x400
    call scan_region
    test eax, eax
    jnz 9f
1:  mov dx, 0xE000
    xor si, si
    mov cx, 0x8000
    call scan_region
    test eax, eax
    jnz 9f
    mov dx, 0xE800
    xor si, si
    mov cx, 0x8000
    call scan_region
    test eax, eax
    jnz 9f
    mov dx, 0xF000
    xor si, si
    mov cx, 0x8000
    call scan_region
    test eax, eax
    jnz 9f
    mov dx, 0xF800
    xor si, si
    mov cx, 0x8000
    call scan_region
9:  ret

/* DX=segment, SI=offset, CX=byte count. Returns EAX=physical or 0.
   Preserves DS. */
scan_region:
    push ds
    push si
    push cx
    mov ds, dx
1:  cmp dword ptr [si], 0x20445352      /* "RSD " */
    jne 2f
    cmp dword ptr [si + 4], 0x20525450  /* "PTR " */
    jne 2f
    call checksum20
    test al, al
    jz 3f
    movzx eax, dx
    shl eax, 4
    movzx ecx, si
    add eax, ecx
    pop cx
    pop si
    pop ds
    ret
2:  add si, 16
    sub cx, 16
    jnz 1b
3:  xor eax, eax
    pop cx
    pop si
    pop ds
    ret

checksum20:
    push cx
    push si
    xor al, al
    mov cx, 20
1:  add al, [si]
    inc si
    dec cx
    jnz 1b
    test al, al
    pop si
    pop cx
    ret

/* ------------------------------------------------------------------ */
/* Kernel loading                                                     */
/* ------------------------------------------------------------------ */
load_kernel:
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov eax, [0x9f00]
    cmp eax, 0x4e52454b
    je 1f
    mov si, offset msg_nohdr
    call puts
    cli
    hlt
1:
    mov eax, [0x9f04]
    mov [k_lba], eax
    mov eax, [0x9f08]
    mov [k_left], eax
    /* Load address is part of the header so mkdisk/fix_layout and the loader
       agree; fall back to the fixed 16 MiB base if it is not patched. */
    mov eax, [0x9f0c]
    test eax, eax
    jnz 9f
    mov eax, 0x01000000
9:  mov [k_dest], eax
    /* The header is image-supplied: keep the whole copy inside the
       kernel's 16..80 MiB reservation and cap the sector count. */
    cmp eax, 0x01000000
    jb 10f
    mov edx, eax
    add edx, 0x04000000
    jc 10f
    mov [k_limit], edx
    cmp dword ptr [k_left], 131072
    ja 10f
    cmp dword ptr [k_left], 0
    jne 2f
    mov si, offset msg_nokern
    call puts
    cli
    hlt
10:
    mov si, offset msg_kbound
    call puts
    cli
    hlt
2:
    cmp dword ptr [k_left], 64
    jbe 3f
    mov word ptr [kdap + 2], 64
    jmp 4f
3:  mov ax, word ptr [k_left]
    mov [kdap + 2], ax
4:
    mov eax, [k_lba]
    mov [kdap + 8], eax
    mov dword ptr [kdap + 12], 0
    mov si, offset kdap
    mov ah, 0x42
    mov dl, [boot_drive]
    int 0x13
    cli
    jc 8f

    /* sectors just read */
    movzx eax, word ptr [kdap + 2]
    shl eax, 9
    mov [pm_count], eax
    mov edx, eax
    shr edx, 9
    add [k_lba], edx
    sub [k_left], edx
    /* Reject a chunk whose destination would leave the reserved window. */
    mov eax, [k_dest]
    add eax, [pm_count]
    jc 11f
    cmp eax, [k_limit]
    ja 11f
    call pm_copy

    cmp dword ptr [k_left], 0
    jne 2b
    ret
11:
    mov si, offset msg_kbound
    call puts
    cli
    hlt
8:
    mov si, offset msg_read
    call puts
    cli
    hlt

/* copy [pm_count] bytes from 0x10000 to [k_dest] via protected mode */
pm_copy:
    cli
    call enter_pm32
    /* now in 32-bit protected mode at pm32_entry; it returns here via pm16_back */
    ret

/* ------------------------------------------------------------------ */
/* Protected mode helper: 32-bit copy, then back to real mode         */
/* ------------------------------------------------------------------ */
enter_pm32:
    lgdt [gdt_desc]
    mov eax, cr0
    or eax, 1
    mov cr0, eax
    .byte 0x66, 0xea
    .long pm32_entry
    .word 0x08
.code32
pm32_entry:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov fs, ax
    mov gs, ax
    mov ss, ax
    mov esi, 0x10000
    mov edi, [k_dest]
    mov ecx, [pm_count]
    add [k_dest], ecx
    shr ecx, 2
    rep movsd
    /* switch to a 16-bit protected-mode code segment before leaving PM */
    .byte 0xea
    .long pm16_code
    .word 0x20
.code16
pm16_code:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov eax, cr0
    and eax, 0xfffffffe
    mov cr0, eax
    .byte 0xea
    .word pm16_back
    .word 0
.code16
pm16_back:
    mov ax, 0
    mov ds, ax
    mov es, ax
    mov ss, ax
    cli
    ret

/* ------------------------------------------------------------------ */
/* VBE                                                                */
/* ------------------------------------------------------------------ */
setup_vbe:
    /* controller info block at 0x500 */
    mov dword ptr [0x500], 0x32454256     /* "VBE2" */
    mov ax, 0x4f00
    mov di, 0x500
    int 0x10
    cli
    cmp ax, 0x004f
    jne vbe_fail
    cmp dword ptr [0x500], 0x41534556     /* "VESA" */
    jne vbe_fail

    mov ax, [0x50e]
    mov [mode_off], ax
    mov ax, [0x510]
    mov [mode_seg], ax
    mov word ptr [best_mode], 0xffff
    mov word ptr [best_score], 0

    mov word ptr [mode_idx], 0
mode_loop:
    cmp word ptr [mode_idx], 256
    jae mode_done
    mov ax, [mode_off]
    mov bx, [mode_seg]
    mov si, [mode_idx]
    shl si, 1
    add si, ax
    mov ds, bx
    mov dx, [si]
    xor ax, ax
    mov ds, ax
    mov ax, dx
    test ax, ax
    jz mode_done
    cmp ax, 0xffff
    je mode_done

    mov [cur_mode], ax
    mov ax, 0x4f01
    mov cx, [cur_mode]
    mov di, 0x700
    int 0x10
    cli
    cmp ax, 0x004f
    jne mode_next

    mov ax, [0x700]
    test ax, 0x0001
    jz mode_next
    test ax, 0x0080
    jz mode_next
    cmp byte ptr [0x719], 32
    jne mode_next
    mov ax, [0x712]
    cmp ax, 800
    jb mode_next
    mov ax, [0x714]
    cmp ax, 600
    jb mode_next

    /* score: exact 1024x768 = 100, 1280x800 = 90, 800x600 = 80, else 10 */
    mov dx, 10
    cmp word ptr [0x712], 1024
    jne 1f
    cmp word ptr [0x714], 768
    jne 1f
    mov dx, 100
    jmp 4f
1:  cmp word ptr [0x712], 1280
    jne 2f
    cmp word ptr [0x714], 800
    jne 2f
    mov dx, 90
    jmp 4f
2:  cmp word ptr [0x712], 800
    jne 4f
    cmp word ptr [0x714], 600
    jne 4f
    mov dx, 80
4:  cmp dx, [best_score]
    jbe mode_next
    mov [best_score], dx
    mov ax, [cur_mode]
    mov [best_mode], ax

mode_next:
    inc word ptr [mode_idx]
    jmp mode_loop

mode_done:
    cmp word ptr [best_mode], 0xffff
    je vbe_fail
    mov ax, 0x4f02
    mov bx, [best_mode]
    or bx, 0x4000
    int 0x10
    cli
    cmp ax, 0x004f
    jne vbe_fail

    /* re-read mode info in case */
    mov ax, 0x4f01
    mov cx, [best_mode]
    mov di, 0x700
    int 0x10
    cli
    cmp ax, 0x004f
    jne vbe_fail

    mov eax, [0x728]                 /* phys base */
    mov [fb_addr], eax
    movzx eax, word ptr [0x710]      /* pitch */
    mov [fb_pitch], ax
    mov ax, [0x712]
    mov [fb_width], ax
    mov ax, [0x714]
    mov [fb_height], ax
    movzx eax, byte ptr [0x719]
    mov [fb_bpp], ax

    /* compute masks from size/position */
    movzx eax, byte ptr [0x71f]
    movzx ecx, byte ptr [0x720]
    call make_mask
    mov [fb_rmask], eax
    movzx eax, byte ptr [0x721]
    movzx ecx, byte ptr [0x722]
    call make_mask
    mov [fb_gmask], eax
    movzx eax, byte ptr [0x723]
    movzx ecx, byte ptr [0x724]
    call make_mask
    mov [fb_bmask], eax
    mov word ptr [fb_present], 1
    ret

vbe_fail:
    mov ax, 3
    int 0x10
    cli
    mov word ptr [fb_present], 0
    ret

/* EAX=size, ECX=pos -> EAX=mask */
make_mask:
    test eax, eax
    jz 2f
    mov edx, 1
    mov ebx, eax
1:  shl edx, 1
    dec ebx
    jnz 1b
    dec edx
    test ecx, ecx
    jz 3f
1:  shl edx, 1
    dec ecx
    jnz 1b
3:  mov eax, edx
    ret
2:  xor eax, eax
    ret

/* ------------------------------------------------------------------ */
/* BootInfo                                                           */
/* ------------------------------------------------------------------ */
build_bootinfo:
    push es
    mov ax, 0
    mov es, ax
    mov di, 0x6000
    mov cx, 128
    xor al, al
    rep stosb
    pop es

    mov dword ptr [0x6000], 0x52524546
    mov dword ptr [0x6004], 0x534f4d55
    mov dword ptr [0x6008], 1          /* boot_type BIOS */
    mov dword ptr [0x600c], 1
    mov dword ptr [0x6010], 0x01000000
    mov dword ptr [0x6014], 0
    mov dword ptr [0x6018], 0x04000000
    mov dword ptr [0x601c], 0
    mov dword ptr [0x6020], 0x6800
    mov dword ptr [0x6024], 0
    movzx eax, word ptr [mm_count]
    mov [0x6028], eax
    mov dword ptr [0x602c], 24

    mov eax, [fb_addr]
    mov [0x6030], eax
    mov dword ptr [0x6034], 0
    movzx eax, word ptr [fb_width]
    mov [0x6038], eax
    movzx eax, word ptr [fb_height]
    mov [0x603c], eax
    movzx eax, word ptr [fb_pitch]
    mov [0x6040], eax
    movzx eax, word ptr [fb_bpp]
    mov [0x6044], eax
    mov eax, [fb_rmask]
    mov [0x6048], eax
    mov eax, [fb_gmask]
    mov [0x604c], eax
    mov eax, [fb_bmask]
    mov [0x6050], eax
    movzx eax, word ptr [fb_present]
    mov [0x6054], eax
    mov eax, [rsdp_phys]
    mov [0x6058], eax
    mov dword ptr [0x605c], 0
    ret

/* ------------------------------------------------------------------ */
/* Page tables and long mode                                          */
/* ------------------------------------------------------------------ */
build_pagetables:
    /* page tables live at physical 0x70000..0x75fff. Access them through
       segment 0x7000 because real-mode offsets are 16-bit. */
    push ds
    push es
    mov ax, 0x7000
    mov ds, ax
    mov es, ax

    /* zero 24 KiB */
    xor di, di
    mov cx, 0x3000
    xor ax, ax
    rep stosw

    /* PML4[0] -> 0x71003 */
    mov dword ptr [0x0000], 0x71003
    mov dword ptr [0x0004], 0

    /* PDPT[0..3] -> 0x72003, 0x73003, 0x74003, 0x75003 */
    mov di, 0x1000
    mov eax, 0x72003
    mov cx, 4
1:  mov [di], eax
    mov dword ptr [di + 4], 0
    add eax, 0x1000
    add di, 8
    loop 1b

    /* PDs: 2048 entries of 2 MiB */
    mov di, 0x2000
    mov eax, 0x00000083
    mov ecx, 2048
1:  mov [di], eax
    mov dword ptr [di + 4], 0
    add eax, 0x00200000
    add di, 8
    dec ecx
    jnz 1b

    pop es
    pop ds
    ret

enter_long_mode:
    cli
    lgdt [gdt_desc]
    mov eax, cr4
    or eax, 0x20                 /* PAE */
    mov cr4, eax
    mov ecx, 0xc0000080
    rdmsr
    or eax, 0x100                /* LME */
    wrmsr
    mov eax, 0x70000
    mov cr3, eax
    mov eax, cr0
    or eax, 0x80000001           /* PG | PE */
    mov cr0, eax
    .byte 0x66, 0xea
    .long long_entry
    .word 0x18
.code64
long_entry:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    mov rsp, 0x90000
    mov edi, 0x6000
    mov rax, 0x01000000
    jmp rax
.code16

/* ------------------------------------------------------------------ */
/* Data                                                               */
/* ------------------------------------------------------------------ */
.align 8
gdt:
    .quad 0
    .quad 0x00cf9a000000ffff       /* 0x08: 32-bit code, base 0, 4G */
    .quad 0x00cf92000000ffff       /* 0x10: data */
    .quad 0x00af9a000000ffff       /* 0x18: 64-bit code */
    .quad 0x00009a000000ffff       /* 0x20: 16-bit code */
gdt_end:
gdt_desc:
    .word gdt_end - gdt - 1
    .long gdt

boot_drive: .byte 0
mm_count:   .word 0
fb_addr:    .long 0
fb_pitch:   .word 0
fb_width:   .word 0
fb_height:  .word 0
fb_bpp:     .word 0
fb_rmask:   .long 0
fb_gmask:   .long 0
fb_bmask:   .long 0
fb_present: .word 0
k_lba:      .long 0
k_left:     .long 0
k_limit:    .long 0
k_dest:     .long 0
pm_count:   .long 0
mode_off:   .word 0
mode_seg:   .word 0
cur_mode:   .word 0
best_mode:  .word 0xffff
best_score: .word 0
mode_idx:   .word 0
rsdp_phys:  .long 0

msg_s2:     .asciz "FerrumOS BIOS loader\n"
msg_e820:   .asciz "  e820: "
msg_acpi:   .asciz "  acpi: rsdp "
msg_kern:   .asciz "  kernel: loaded\n"
msg_vbe:    .asciz "  vbe: linear framebuffer @ 0x"
msg_vgafail:.asciz "  vbe: VGA text fallback\n"
msg_lm:     .asciz "  entering long mode\n"
msg_nohdr:  .asciz "bad kernel header\n"
msg_nokern: .asciz "zero kernel size\n"
msg_kbound: .asciz "kernel load exceeds reserved window\n"
msg_read:   .asciz "disk read error\n"

.align 4
kdap:
    .byte 0x10, 0
    .word 64
    .word 0x0000
    .word 0x1000
    .quad 1

/* Pad so the kernel header at offset 0x1F00 is inside loaded stage2 */
.org 0x1F00
    .long 0x4e52454b
    .long 128
    .long 0
    .long 0x00100000
    .long 0, 0, 0, 0
