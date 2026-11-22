/*
 * zsh_hello.c - a minimal but real zsh 5.9 dynamically loadable module.
 *
 * Built by tests/zsh/zsh_test.py with the host gcc against the zsh 5.9
 * development headers:
 *
 *   gcc -fPIC -shared -DMODULE -I<prefix>/usr/include/zsh ...
 *
 * -DMODULE is required: it stops zsh.mdh from renaming setup_/boot_/... to
 * the statically linked zsh/main names.  zsh's module.c looks these exact
 * symbols up with dlsym() after dlopen().
 *
 * The module uses the documented features ABI rather than calling
 * addbuiltins() directly: features_() publishes the builtin table and
 * enables_()/cleanup_() go through featuresarray()/handlefeatures()/
 * setfeatureenables().  That makes unloading remove the builtin before
 * dlclose(), so a stale handler cannot survive in the builtin hash table.
 */
#include "zsh.mdh"

static int
bin_zsh_hello(char *nam, char **args, UNUSED(Options ops), UNUSED(int func))
{
    int i;

    printf("zsh_hello: real zsh module builtin OK (name=%s argc=%d",
           nam, (int)arrlen(args));
    for (i = 0; args[i]; i++)
        printf(" argv[%d]=%s", i, args[i]);
    printf(")\n");
    fflush(stdout);
    return 0;
}

static struct builtin bintab[] = {
    BUILTIN("zsh_hello", 0, bin_zsh_hello, 0, -1, 0, NULL, NULL),
};

static struct features module_features = {
    bintab, sizeof(bintab) / sizeof(*bintab),
    NULL, 0,                    /* no conditions */
    NULL, 0,                    /* no math functions */
    NULL, 0,                    /* no parameters */
    0
};

int
setup_(UNUSED(Module m))
{
    printf("zsh_hello: setup_ OK\n");
    fflush(stdout);
    return 0;
}

int
features_(Module m, char ***features)
{
    *features = featuresarray(m, &module_features);
    return 0;
}

int
enables_(Module m, int **enables)
{
    return handlefeatures(m, &module_features, enables);
}

int
boot_(UNUSED(Module m))
{
    printf("zsh_hello: boot_ OK\n");
    fflush(stdout);
    return 0;
}

int
cleanup_(Module m)
{
    printf("zsh_hello: cleanup_ OK\n");
    fflush(stdout);
    return setfeatureenables(m, &module_features, NULL);
}

int
finish_(UNUSED(Module m))
{
    printf("zsh_hello: finish_ OK\n");
    fflush(stdout);
    return 0;
}
