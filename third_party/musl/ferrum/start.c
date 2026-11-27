/* FerrumOS native SDK startup for the musl/libc++ runtime.
 *
 * The kernel enters the image with RSP pointing at
 * [argc][argv0..argvN-1][NULL][envp0..envpM-1][NULL][auxv...], and
 * `ferrum/crt0.S` calls this with that stack pointer.  musl's
 * __libc_start_main does the rest: TCB/TLS, stdio, locale, constructors,
 * then main; its return value exits through musl's exit path.
 */

typedef int (*ferrum_main_fn)(int, char **, char **);

extern int __libc_start_main(ferrum_main_fn main, int argc, char **argv,
                             void (*init)(void), void (*fini)(void),
                             void (*rtld_fini)(void));

extern int main(int, char **, char **);

void __ferrum_musl_start(long *p)
{
	__libc_start_main(main, (int)p[0], (char **)(p + 1), 0, 0, 0);
	for (;;) { }
}
