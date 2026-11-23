/* Minimal GTK4 hello for FerrumOS Linux-ABI bring-up.
 *
 * GTK4 has no gtk_main(); this uses a plain GMainLoop and the cairo GSK
 * renderer (GSK_RENDERER=cairo), so it needs wl_shm but no EGL/GBM.
 */
#include <stdio.h>
#include <stdlib.h>
#include <gtk/gtk.h>

static int draw_count;
static int mapped;

static void on_draw(GtkDrawingArea *area, cairo_t *cr,
                    int w, int h, gpointer data)
{
    (void)area;
    (void)data;
    draw_count++;
    cairo_set_source_rgb(cr, 1.0, 0.0, 0.0);
    cairo_rectangle(cr, 0, 0, w / 3.0, h);
    cairo_fill(cr);
    cairo_set_source_rgb(cr, 0.0, 1.0, 0.0);
    cairo_rectangle(cr, w / 3.0, 0, w / 3.0, h);
    cairo_fill(cr);
    cairo_set_source_rgb(cr, 0.0, 0.0, 1.0);
    cairo_rectangle(cr, 2.0 * w / 3.0, 0, w - 2.0 * w / 3.0, h);
    cairo_fill(cr);
    cairo_set_source_rgb(cr, 1.0, 0.0, 1.0);
    cairo_rectangle(cr, w / 2.0 - 20, h / 2.0 - 20, 40, 40);
    cairo_fill(cr);
    printf("GTK4-DRAW-OK %d %dx%d\n", draw_count, w, h);
    fflush(stdout);
}

static void on_map(GtkWidget *widget, gpointer data)
{
    (void)widget;
    (void)data;
    mapped = 1;
    printf("GTK4-MAP-OK\n");
    fflush(stdout);
}

static gboolean on_quit(gpointer data)
{
    printf("GTK4-HOLD-DONE draw=%d mapped=%d\n", draw_count, mapped);
    fflush(stdout);
    g_main_loop_quit((GMainLoop *)data);
    return G_SOURCE_REMOVE;
}

int main(int argc, char **argv)
{
    GtkWidget *window, *box, *label, *area;
    GdkDisplay *display;
    GMainLoop *loop;
    const char *hold_env;
    guint hold = 20;

    (void)argc;
    (void)argv;
    printf("GTK4-BEFORE-INIT\n");
    fflush(stdout);

    if (!gtk_init_check()) {
        printf("GTK4-INIT-FAIL (gtk_init_check returned FALSE)\n");
        fflush(stdout);
        return 2;
    }
    display = gdk_display_get_default();
    printf("GTK4-INIT-OK display=%s type=%s\n",
           display ? gdk_display_get_name(display) : "(null)",
           display ? G_OBJECT_TYPE_NAME(display) : "(null)");
    fflush(stdout);

    window = gtk_window_new();
    gtk_window_set_title(GTK_WINDOW(window), "FerrumOS GTK4");
    gtk_window_set_default_size(GTK_WINDOW(window), 480, 240);
    gtk_window_set_decorated(GTK_WINDOW(window), FALSE);

    box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
    gtk_window_set_child(GTK_WINDOW(window), box);
    label = gtk_label_new("FerrumOS GTK4 native window");
    gtk_box_append(GTK_BOX(box), label);

    area = gtk_drawing_area_new();
    gtk_widget_set_size_request(area, 480, 200);
    gtk_widget_set_vexpand(area, TRUE);
    gtk_drawing_area_set_draw_func(GTK_DRAWING_AREA(area), on_draw, NULL, NULL);
    gtk_box_append(GTK_BOX(box), area);

    g_signal_connect(window, "map", G_CALLBACK(on_map), NULL);
    gtk_window_present(GTK_WINDOW(window));
    printf("GTK4-SHOW-OK visible=%d\n", gtk_widget_get_visible(window));
    fflush(stdout);

    hold_env = g_getenv("GTK_HOLD");
    if (hold_env && *hold_env) {
        long v = strtol(hold_env, NULL, 10);
        if (v > 0 && v < 3600) {
            hold = (guint)v;
        }
    }
    loop = g_main_loop_new(NULL, FALSE);
    g_timeout_add_seconds(hold, on_quit, loop);
    g_main_loop_run(loop);

    printf("GTK4-MAIN-EXIT draw=%d mapped=%d\n", draw_count, mapped);
    fflush(stdout);
    return 0;
}
