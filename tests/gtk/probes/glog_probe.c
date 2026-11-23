/* Isolate GLib's critical/message logging path (g_log -> iconv). */
#include <glib.h>
#include <stdio.h>

int main(void)
{
    printf("GLOG-PROBE start charset=%s\n", g_get_charset(NULL) ? "?" : "?");
    g_log("GLOG", G_LOG_LEVEL_MESSAGE, "message ASCII");
    g_log("GLOG", G_LOG_LEVEL_CRITICAL, "critical ASCII");
    g_printerr("GLOG-PROBE printerr ASCII\n");
    printf("GLOG-PROBE-OK\n");
    return 0;
}
