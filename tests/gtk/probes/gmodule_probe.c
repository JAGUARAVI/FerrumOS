/* Mimic GTK's _gtk_module_has_mixed_deps() exactly through GModule. */
#include <gmodule.h>
#include <stdio.h>

int main(void)
{
    GModule *m;
    gpointer f = NULL;
    gboolean ok;

    printf("GMODULE-PROBE start\n");
    m = g_module_open(NULL, 0);
    printf("GMODULE-PROBE open=%p err=%s\n", (void *)m,
           g_module_error() ? g_module_error() : "(none)");
    if (!m)
        return 1;
    ok = g_module_symbol(m, "gtk_progress_get_type", &f);
    printf("GMODULE-PROBE missing ok=%d f=%p err=%s\n", ok, f,
           g_module_error() ? g_module_error() : "(none)");
    ok = g_module_symbol(m, "printf", &f);
    printf("GMODULE-PROBE printf ok=%d f=%p err=%s\n", ok, f,
           g_module_error() ? g_module_error() : "(none)");
    g_module_close(m);
    printf("GMODULE-PROBE-OK\n");
    return 0;
}
