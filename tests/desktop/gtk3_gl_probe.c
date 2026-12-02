/* gtk3-gl-probe: a real GTK3 GtkGLArea client for the GNOME/Xwayland gate.
 *
 * The existing GTK lane forces the cairo renderer; this program is the
 * opposite: it creates a GtkGLArea, makes its GdkGLContext current, prints
 * the actual GL vendor/renderer/version and clears the framebuffer to a
 * known colour.  That proves a toolkit GL widget (not just a probe) reaches
 * the guest virgl renderer through Xwayland/GLX.
 *
 * It exits after GTK_GL_HOLD seconds (default 8) so the gate cannot hang.
 */
#include <gtk/gtk.h>
#include <GL/gl.h>
#include <stdio.h>
#include <stdlib.h>

static int draws;

static gboolean on_render(GtkGLArea *area, GdkGLContext *context, gpointer data) {
    (void)context;
    (void)data;
    gtk_gl_area_make_current(area);
    GError *err = gtk_gl_area_get_error(area);
    if (err != NULL) {
        printf("GTK3-GL-ERROR %s\n", err->message);
        fflush(stdout);
        return TRUE;
    }
    const GLubyte *vendor = glGetString(GL_VENDOR);
    const GLubyte *renderer = glGetString(GL_RENDERER);
    const GLubyte *version = glGetString(GL_VERSION);
    if (draws == 0) {
        printf("GTK3-GL-VENDOR %s\n", vendor ? (const char *)vendor : "(null)");
        printf("GTK3-GL-RENDERER %s\n",
               renderer ? (const char *)renderer : "(null)");
        printf("GTK3-GL-VERSION %s\n", version ? (const char *)version : "(null)");
        fflush(stdout);
    }
    draws++;
    glViewport(0, 0, gtk_widget_get_allocated_width(GTK_WIDGET(area)),
               gtk_widget_get_allocated_height(GTK_WIDGET(area)));
    glClearColor(0.10f, 0.70f, 0.20f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glFlush();
    printf("GTK3-GL-DRAW %d\n", draws);
    fflush(stdout);
    return TRUE;
}

static gboolean on_quit(gpointer data) {
    (void)data;
    printf("GTK3-GL-HOLD-DONE draws=%d\n", draws);
    fflush(stdout);
    gtk_main_quit();
    return G_SOURCE_REMOVE;
}

int main(int argc, char **argv) {
    unsigned hold = 8;
    const char *h = getenv("GTK_GL_HOLD");
    if (h && *h) hold = (unsigned)atoi(h);

    if (!gtk_init_check(&argc, &argv)) {
        printf("GTK3-GL-INIT-FAIL\n");
        fflush(stdout);
        return 2;
    }
    GtkWidget *window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "FerrumOS GTK3 GL");
    gtk_window_set_default_size(GTK_WINDOW(window), 360, 240);
    gtk_window_set_decorated(GTK_WINDOW(window), FALSE);
    GtkWidget *area = gtk_gl_area_new();
    gtk_gl_area_set_has_depth_buffer(GTK_GL_AREA(area), FALSE);
    g_signal_connect(area, "render", G_CALLBACK(on_render), NULL);
    gtk_container_add(GTK_CONTAINER(window), area);
    g_signal_connect(window, "destroy", G_CALLBACK(gtk_main_quit), NULL);
    gtk_widget_show_all(window);
    printf("GTK3-GL-MAPPED\n");
    fflush(stdout);
    g_timeout_add_seconds(hold, on_quit, NULL);
    gtk_main();
    return 0;
}
