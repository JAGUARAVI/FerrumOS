/* Native-ABI hello used by the Python/Node build-and-run gates.
 *
 * It is compiled *inside the guest* by Clang against the staged musl 1.2.5
 * native runtime, linked at 0x10000400000 with no Linux ABI surface, and
 * then executed by the FerrumOS shell (not by `linux`).
 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int cmpi(const void *a, const void *b)
{
    return *(const int *)a - *(const int *)b;
}

int main(int argc, char **argv)
{
    int v[5] = {4, 1, 5, 2, 3};
    qsort(v, 5, sizeof v[0], cmpi);
    char *p = malloc(32);
    if (!p)
        return 1;
    snprintf(p, 32, "%s-%d", argc > 1 ? argv[1] : "native", v[4]);
    printf("NATIVE-BUILD ok sorted=%d%d%d%d%d str=%s\n", v[0], v[1], v[2],
           v[3], v[4], p);
    free(p);
    return 0;
}
