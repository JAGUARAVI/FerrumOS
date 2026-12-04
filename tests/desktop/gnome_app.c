/*
 * gnome-app: a small GTK3 application window used by the GNOME desktop gate.
 *
 * It is a normal Wayland (or X11) client through the Linux ABI; GNOME Shell
 * discovers it through its desktop entry and launches it, then the gate uses
 * the window to prove real Mutter window management (move, resize, maximize,
 * alt-tab, second workspace).  The window paints four solid quadrants so QMP
 * pixels can identify it independent of the theme, and it logs the toplevel
 * geometry it really has after every configure so the gate can assert the
 * manager asked for a new size instead of guessing from pixels alone.
 *
 * Usage: gnome-app [--title TITLE] [--app-id ID] [--width W] [--height H]
 *                   [--quadrants RRGGBB,RRGGBB,RRGGBB,RRGGBB]
 *
 * Markers:
 *   GNOME-APP-READY pid=<pid> id=<app-id> title=<title>
 *   GNOME-APP-CONFIGURE w=<width> h=<height> state=<state-bits>
 *   GNOME-APP-KEY keyval=<keyval> name=<key-name>
 *   GNOME-APP-CLOSE
 */
#define _GNU_SOURCE
#include <gtk/gtk.h>
#include <gdk/gdk.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <unistd.h>

static const char *g_title = "Ferrum GNOME App";
static const char *g_app_id = "org.ferrum.GnomeApp";
static int g_width = 420;
static int g_height = 320;
static GdkRGBA g_quads[4];
static int g_configure_logged;

static void log_line(const char *fmt, ...) __attribute__((format(printf, 1, 2)));
static void log_line(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vfprintf(stdout, fmt, ap);
    va_end(ap);
    fputc('\n', stdout);
    fflush(stdout);
}

static void parse_quadrants(const char *spec) {
    /* Four comma separated RRGGBB values: top-left, top-right,
     * bottom-left, bottom-right. */
    char buf[128];
    snprintf(buf, sizeof(buf), "%s", spec);
    char *save = NULL;
    char *tok = strtok_r(buf, ",", &save);
    for (int i = 0; i < 4 && tok; i++, tok = strtok_r(NULL, ",", &save)) {
        unsigned int v = (unsigned int)strtoul(tok, NULL, 16);
        g_quads[i].red = ((v >> 16) & 0xff) / 255.0;
        g_quads[i].green = ((v >> 8) & 0xff) / 255.0;
        g_quads[i].blue = (v & 0xff) / 255.0;
        g_quads[i].alpha = 1.0;
    }
}

static gboolean on_draw(GtkWidget *widget, cairo_t *cr, gpointer data) {
    (void)widget;
    (void)data;
    int w = gtk_widget_get_allocated_width(widget);
    int h = gtk_widget_get_allocated_height(widget);
    int hw = (w + 1) / 2, hh = (h + 1) / 2;
    struct { int x, y, w, h; } rects[4] = {
        {0, 0, hw, hh}, {hw, 0, w - hw, hh},
        {0, hh, hw, h - hh}, {hw, hh, w - hw, h - hh},
    };
    for (int i = 0; i < 4; i++) {
        gdk_cairo_set_source_rgba(cr, &g_quads[i]);
        cairo_rectangle(cr, rects[i].x, rects[i].y, rects[i].w, rects[i].h);
        cairo_fill(cr);
    }
    /* A dark band with the title text gives the gate a text-shaped region
     * that is not any of the quadrant colours. */
    gdk_cairo_set_source_rgba(cr, &(GdkRGBA){0.05, 0.06, 0.09, 1.0});
    cairo_rectangle(cr, 0, 0, w, 28);
    cairo_fill(cr);
    return FALSE;
}

static void log_configure(GtkWidget *widget, GdkEventConfigure *ev,
                          gpointer data) {
    (void)widget;
    (void)data;
    if (g_configure_logged == (ev->width * 100000 + ev->height))
        return;
    g_configure_logged = ev->width * 100000 + ev->height;
    GdkWindow *win = gtk_widget_get_window(widget);
    GdkWindowState st = win ? gdk_window_get_state(win) : 0;
    log_line("GNOME-APP-CONFIGURE w=%d h=%d state=%u", ev->width, ev->height,
             (unsigned)st);
    gtk_widget_queue_draw(widget);
}

static gboolean on_key(GtkWidget *widget, GdkEventKey *ev, gpointer data) {
    (void)widget;
    (void)data;
    log_line("GNOME-APP-KEY keyval=%u name=%s", ev->keyval,
             gdk_keyval_name(ev->keyval) ? gdk_keyval_name(ev->keyval) : "?");
    if (ev->keyval == GDK_KEY_q)
        gtk_main_quit();
    return FALSE;
}

static void on_destroy(GtkWidget *widget, gpointer data) {
    (void)widget;
    (void)data;
    log_line("GNOME-APP-CLOSE");
    gtk_main_quit();
}

static void activate(GtkApplication *app, gpointer data) {
    (void)data;
    GtkWidget *win = gtk_application_window_new(app);
    gtk_window_set_title(GTK_WINDOW(win), g_title);
    gtk_window_set_default_size(GTK_WINDOW(win), g_width, g_height);
    gtk_widget_set_name(win, "ferrum-gnome-app");
    GtkWidget *area = gtk_drawing_area_new();
    gtk_container_add(GTK_CONTAINER(win), area);
    g_signal_connect(area, "draw", G_CALLBACK(on_draw), NULL);
    g_signal_connect(win, "configure-event", G_CALLBACK(log_configure), NULL);
    g_signal_connect(win, "key-press-event", G_CALLBACK(on_key), NULL);
    g_signal_connect(win, "destroy", G_CALLBACK(on_destroy), NULL);
    gtk_widget_show_all(win);
    log_line("GNOME-APP-READY pid=%d id=%s title=%s", (int)getpid(), g_app_id,
             g_title);
}

int main(int argc, char **argv) {
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--title") == 0 && i + 1 < argc) {
            g_title = argv[++i];
        } else if (strcmp(argv[i], "--app-id") == 0 && i + 1 < argc) {
            g_app_id = argv[++i];
        } else if (strcmp(argv[i], "--width") == 0 && i + 1 < argc) {
            g_width = atoi(argv[++i]);
        } else if (strcmp(argv[i], "--height") == 0 && i + 1 < argc) {
            g_height = atoi(argv[++i]);
        } else if (strcmp(argv[i], "--quadrants") == 0 && i + 1 < argc) {
            parse_quadrants(argv[++i]);
        } else {
            fprintf(stderr,
                    "usage: gnome-app [--title T] [--app-id ID] "
                    "[--width W] [--height H] [--quadrants A,B,C,D]\n");
            return 2;
        }
    }
    /* Defaults are the four FerrumOS accent colours, distinct from the
     * Adwaita/GNOME wallpaper palette. */
    if (g_quads[0].alpha == 0.0) {
        parse_quadrants("d94f4f,4fd97a,4f7ad9,d9c94f");
    }
    GtkApplication *app = gtk_application_new(g_app_id,
                                             G_APPLICATION_DEFAULT_FLAGS);
    g_signal_connect(app, "activate", G_CALLBACK(activate), NULL);
    int rc = g_application_run(G_APPLICATION(app), 1, (char *[]){ (char *)argv[0], NULL });
    g_object_unref(app);
    return rc;
}
