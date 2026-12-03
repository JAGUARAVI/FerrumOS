/* gtk4-gl-probe: a real GTK4 GtkGLArea client for the GNOME/Xwayland gate.
 *
 * GTK4 uses OpenGL ES through GDK; this widget makes its context current,
 * prints the GLES renderer and clears to a known colour.  The GNOME gate
 * runs it with GDK_BACKEND=x11 so the path is Xwayland -> virgl, not the
 * native compositor's wl_shm surface.
 */
#include <gtk/gtk.h>
#include <GLES2/gl2.h>
#include <stdio.h>
#include <stdlib.h>

static int draws;

static void on_realize(GtkGLArea *area, gpointer data) {
    (void)data;
    gtk_gl_area_make_current(area);
    GError *err = gtk_gl_area_get_error(area);
    if (err != NULL) {
        printf("GTK4-GL-ERROR %s\n", err->message);
        fflush(stdout);
        return;
    }
    const GLubyte *vendor = glGetString(GL_VENDOR);
    const GLubyte *renderer = glGetString(GL_RENDERER);
    const GLubyte *version = glGetString(GL_VERSION);
    printf("GTK4-GL-VENDOR %s\n", vendor ? (const char *)vendor : "(null)");
    printf("GTK4-GL-RENDERER %s\n",
           renderer ? (const char *)renderer : "(null)");
    printf("GTK4-GL-VERSION %s\n", version ? (const char *)version : "(null)");
    fflush(stdout);
}

static gboolean on_render(GtkGLArea *area, GdkGLContext *context, gpointer data) {
    (void)context;
    (void)data;
    gtk_gl_area_make_current(area);
    if (gtk_gl_area_get_error(area) != NULL)
        return TRUE;
    draws++;
    glViewport(0, 0, gtk_widget_get_allocated_width(GTK_WIDGET(area)),
               gtk_widget_get_allocated_height(GTK_WIDGET(area)));
    glClearColor(0.10f, 0.70f, 0.20f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    glFlush();
    printf("GTK4-GL-DRAW %d\n", draws);
    fflush(stdout);
    return TRUE;
}

static gboolean on_quit(gpointer data) {
    (void)data;
    printf("GTK4-GL-HOLD-DONE draws=%d\n", draws);
    fflush(stdout);
    g_application_quit(G_APPLICATION(data));
    return G_SOURCE_REMOVE;
}

static void on_activate(GtkApplication *app, gpointer data) {
    unsigned hold = 8;
    const char *h = getenv("GTK_GL_HOLD");
    if (h && *h) hold = (unsigned)atoi(h);
    GtkWidget *window = gtk_application_window_new(app);
    gtk_window_set_title(GTK_WINDOW(window), "FerrumOS GTK4 GL");
    gtk_window_set_default_size(GTK_WINDOW(window), 360, 240);
    gtk_window_set_decorated(GTK_WINDOW(window), FALSE);
    GtkWidget *area = gtk_gl_area_new();
    g_signal_connect(area, "realize", G_CALLBACK(on_realize), NULL);
    g_signal_connect(area, "render", G_CALLBACK(on_render), NULL);
    gtk_window_set_child(GTK_WINDOW(window), area);
    gtk_widget_show(window);
    printf("GTK4-GL-MAPPED\n");
    fflush(stdout);
    g_timeout_add_seconds(hold, on_quit, app);
}

int main(int argc, char **argv) {
    GtkApplication *app = gtk_application_new("os.ferrum.GtkGlProbe",
                                              G_APPLICATION_DEFAULT_FLAGS);
    g_signal_connect(app, "activate", G_CALLBACK(on_activate), NULL);
    int st = g_application_run(G_APPLICATION(app), argc, argv);
    g_object_unref(app);
    return st;
}
