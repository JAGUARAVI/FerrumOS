/* GModule check with libgtk-3 loaded but without gtk_init()/Wayland. */
#include <gtk/gtk.h>
#include <gmodule.h>
#include <stdio.h>

int main(void)
{
    GModule *m;
    gpointer f = NULL;
    gboolean ok;

    printf("GTK-GMODULE-PROBE start (gtk %d.%d.%d)\n",
           gtk_get_major_version(), gtk_get_minor_version(), gtk_get_micro_version());
    m = g_module_open(NULL, 0);
    printf("GTK-GMODULE open=%p err=%s\n", (void *)m,
           g_module_error() ? g_module_error() : "(none)");
    if (!m)
        return 1;
    ok = g_module_symbol(m, "gtk_progress_get_type", &f);
    printf("GTK-GMODULE missing ok=%d f=%p err=%s\n", ok, f,
           g_module_error() ? g_module_error() : "(none)");
    ok = g_module_symbol(m, "gtk_init_check", &f);
    printf("GTK-GMODULE gtk_init_check ok=%d f=%p err=%s\n", ok, f,
           g_module_error() ? g_module_error() : "(none)");
    g_module_close(m);
    printf("GTK-GMODULE-OK\n");
    return 0;
}
