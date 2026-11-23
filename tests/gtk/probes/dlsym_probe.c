/* Minimal probe for the GTK module-version check:
 *   g_module_open(NULL, 0); g_module_symbol(..., "gtk_progress_get_type")
 * On Linux this is a normal NULL dlsym result.  A fatal lookup error here
 * would abort gtk_init before any display connection.
 */
#include <dlfcn.h>
#include <stdio.h>

int main(void)
{
    void *h;
    void *p;
    const char *e;

    printf("DLSYM-PROBE start\n");
    h = dlopen(NULL, 0);
    printf("DLSYM-PROBE dlopen(NULL)=%p err=%s\n", h, dlerror() ?: "(none)");
    if (!h)
        return 1;
    dlerror();
    p = dlsym(h, "gtk_progress_get_type");
    e = dlerror();
    printf("DLSYM-PROBE missing-symbol=%p err=%s\n", p, e ?: "(none)");
    dlerror();
    p = dlsym(h, "printf");
    e = dlerror();
    printf("DLSYM-PROBE printf=%p err=%s\n", p, e ?: "(none)");
    printf("DLSYM-PROBE-OK\n");
    dlclose(h);
    return 0;
}
