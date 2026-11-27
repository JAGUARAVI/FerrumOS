/* FerrumOS native ABI: static TLS initialisation for musl.
 *
 * Replaces musl's src/env/__init_tls.c.  The algorithm is musl's own,
 * unchanged; only the *source* of the PT_TLS description differs.
 *
 * musl normally finds PT_TLS by walking the program headers at AT_PHDR.  The
 * native SDK emits a static ET_EXEC whose ELF header is not part of any
 * PT_LOAD, so the kernel legitimately publishes no AT_PHDR
 * (kernel/src/elf.rs::load_image).  The linker therefore exports the PT_TLS
 * description as symbols, and this file reads them:
 *
 *   __ferrum_tls_start   first byte of the .tdata file image
 *   __ferrum_tls_filesz  PT_TLS p_filesz
 *   __ferrum_tls_memsz   PT_TLS p_memsz
 *   __ferrum_tls_align   PT_TLS p_align
 *
 * musl then builds its own TCB (dtv + TLS blocks + struct pthread) with
 * __copy_tls and installs it with SYS_SET_TLS (native 88, an alias of
 * arch_prctl ARCH_SET_FS).  The kernel's own PT_TLS block is still mapped
 * at USER_TLS_BASE and is simply unused; keeping that mapping is what makes
 * a program work even if this init fails, and it costs one 4 KiB block.
 */

#define SYSCALL_NO_TLS 1
#include <elf.h>
#include <limits.h>
#include <sys/mman.h>
#include <string.h>
#include <stddef.h>
#include "pthread_impl.h"
#include "libc.h"
#include "atomic.h"
#include "syscall.h"

volatile int __thread_list_lock;

int __init_tp(void *p)
{
	pthread_t td = p;
	td->self = td;
	int r = __set_thread_area(TP_ADJ(p));
	if (r < 0) return -1;
	if (!r) libc.can_do_threads = 1;
	td->detach_state = DT_JOINABLE;
	td->tid = (pid_t)__syscall(SYS_gettid);
	td->locale = &libc.global_locale;
	td->robust_list.head = &td->robust_list.head;
	td->sysinfo = __sysinfo;
	td->next = td->prev = td;
	return 0;
}

static struct builtin_tls {
	char c;
	struct pthread pt;
	void *space[16];
} builtin_tls[1];
#define MIN_TLS_ALIGN offsetof(struct builtin_tls, pt)

static struct tls_module main_tls;

void *__copy_tls(unsigned char *mem)
{
	pthread_t td;
	struct tls_module *p;
	size_t i;
	uintptr_t *dtv;

#ifdef TLS_ABOVE_TP
	dtv = (uintptr_t*)(mem + libc.tls_size) - (libc.tls_cnt + 1);

	mem += -((uintptr_t)mem + sizeof(struct pthread)) & (libc.tls_align-1);
	td = (pthread_t)mem;
	mem += sizeof(struct pthread);

	for (i=1, p=libc.tls_head; p; i++, p=p->next) {
		dtv[i] = (uintptr_t)(mem + p->offset) + DTP_OFFSET;
		memcpy(mem + p->offset, p->image, p->len);
	}
#else
	dtv = (uintptr_t *)mem;

	mem += libc.tls_size - sizeof(struct pthread);
	mem -= (uintptr_t)mem & (libc.tls_align-1);
	td = (pthread_t)mem;

	for (i=1, p=libc.tls_head; p; i++, p=p->next) {
		dtv[i] = (uintptr_t)(mem - p->offset) + DTP_OFFSET;
		memcpy(mem - p->offset, p->image, p->len);
	}
#endif
	dtv[0] = libc.tls_cnt;
	td->dtv = dtv;
	return td;
}

/* The four-word descriptor that tools/ferrum-sdk/lib/tls_desc.S emits into
 * every image linked with ferrum-tls.ld.  A NULL symbol means the program
 * has no thread-locals. */
extern const uintptr_t __ferrum_tls_desc[] __attribute__((__weak__));

#if ULONG_MAX == 0xffffffff
typedef Elf32_Phdr Phdr;
#else
typedef Elf64_Phdr Phdr;
#endif

extern weak hidden const size_t _DYNAMIC[];

static void static_init_tls(size_t *aux)
{
	unsigned char *p;
	size_t n;
	Phdr *phdr, *tls_phdr=0;
	size_t base = 0;
	void *mem;

	/* A program with no thread-locals links no PT_TLS; musl still needs a
	 * TCB for errno and the pthread self pointer, which the builtin
	 * block below serves. */
	if (__ferrum_tls_desc && __ferrum_tls_desc[2]) {
		main_tls.image = (void *)__ferrum_tls_desc[0];
		main_tls.len = __ferrum_tls_desc[1];
		main_tls.size = __ferrum_tls_desc[2];
		main_tls.align = __ferrum_tls_desc[3] ? __ferrum_tls_desc[3] : 8;
		libc.tls_cnt = 1;
		libc.tls_head = &main_tls;
	} else if (aux[AT_PHDR] && aux[AT_PHNUM]) {
		/* ET_DYN fallback: the ELF header is inside a PT_LOAD. */
		for (p=(void *)aux[AT_PHDR],n=aux[AT_PHNUM]; n; n--,p+=aux[AT_PHENT]) {
			phdr = (void *)p;
			if (phdr->p_type == PT_PHDR)
				base = aux[AT_PHDR] - phdr->p_vaddr;
			if (phdr->p_type == PT_DYNAMIC && _DYNAMIC)
				base = (size_t)_DYNAMIC - phdr->p_vaddr;
			if (phdr->p_type == PT_TLS)
				tls_phdr = phdr;
		}
		if (tls_phdr) {
			main_tls.image = (void *)(base + tls_phdr->p_vaddr);
			main_tls.len = tls_phdr->p_filesz;
			main_tls.size = tls_phdr->p_memsz;
			main_tls.align = tls_phdr->p_align;
			libc.tls_cnt = 1;
			libc.tls_head = &main_tls;
		}
	}

	main_tls.size += (-main_tls.size - (uintptr_t)main_tls.image)
		& (main_tls.align-1);
#ifdef TLS_ABOVE_TP
	main_tls.offset = GAP_ABOVE_TP;
	main_tls.offset += (-GAP_ABOVE_TP + (uintptr_t)main_tls.image)
		& (main_tls.align-1);
#else
	main_tls.offset = main_tls.size;
#endif
	if (main_tls.align < MIN_TLS_ALIGN) main_tls.align = MIN_TLS_ALIGN;

	libc.tls_align = main_tls.align;
	libc.tls_size = 2*sizeof(void *) + sizeof(struct pthread)
#ifdef TLS_ABOVE_TP
		+ main_tls.offset
#endif
		+ main_tls.size + main_tls.align
		+ MIN_TLS_ALIGN-1 & -MIN_TLS_ALIGN;

	/* The native SDK guarantees a demand-zero mmap arena and a 64 MiB
	 * window, so the generic path is always used; the builtin block would
	 * alias the TCB and is only a size check. */
	if (libc.tls_size > sizeof builtin_tls) {
		mem = (void *)__syscall(
			SYS_mmap,
			0, libc.tls_size, PROT_READ|PROT_WRITE,
			MAP_ANONYMOUS|MAP_PRIVATE, -1, 0);
		/* -4095...-1 cast to void * will crash on dereference anyway,
		 * so don't bloat the init code checking for error codes and
		 * explicitly calling a_crash(). */
	} else {
		mem = builtin_tls;
	}

	/* Failure to initialize thread pointer is always fatal. */
	if (__init_tp(__copy_tls(mem)) < 0)
		a_crash();
}

weak_alias(static_init_tls, __init_tls);
