/* Negative test module: references a symbol the kernel does not export.
 * init_module must fail with ENOENT before any module code runs, leaving no
 * module, device or arena allocation behind.  Never linked into the kernel. */
#include "fmod.h"

static const char fmod_bad_info[] __attribute__((section(".modinfo"), used)) =
    "name=fmodbad\0"
    "version=0.1\0"
    "license=FerrumOS\0"
    "vermagic=6.1.0-ferrum\0";

extern void fmod_symbol_that_does_not_exist(void);

int fmod_init(void)
{
    fmod_symbol_that_does_not_exist();
    return 0;
}

void fmod_exit(void)
{
}
