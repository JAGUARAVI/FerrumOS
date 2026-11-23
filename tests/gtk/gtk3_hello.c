/* Minimal GTK3 hello for FerrumOS Linux-ABI bring-up.
 *
 * This is a real GTK3 program (not a reimplementation).  It creates one
 * undecorated toplevel with a label and a cairo drawing area, paints known
 * colours so a QMP screendump can verify the surface, and exits after
 * GTK_HOLD seconds (default 20) so an automated run cannot hang forever.
 *
 * Every milestone is printed with a stable marker; the harness treats a
 * missing marker as a blocker rather than inferring success from exit 0.
 */
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <gtk/gtk.h>

static int draw_count;
static int mapped;

static gboolean on_draw(GtkWidget *widget, cairo_t *cr, gpointer data)
{
    int w = gtk_widget_get_allocated_width(widget);
    int h = gtk_widget_get_allocated_height(widget);
    (void)data;

    draw_count++;
    /* Three vertical bands plus a centre square: easy to verify in a PPM. */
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

    printf("GTK3-DRAW-OK %d %dx%d\n", draw_count, w, h);
    fflush(stdout);
    return FALSE;
}

static gboolean on_map(GtkWidget *widget, GdkEvent *event, gpointer data)
{
    GtkAllocation a;
    (void)event;
    (void)data;
    gtk_widget_get_allocation(widget, &a);
    mapped = 1;
    printf("GTK3-MAP-OK %dx%d\n", a.width, a.height);
    fflush(stdout);
    return FALSE;
}

static gboolean on_quit(gpointer data)
{
    (void)data;
    printf("GTK3-HOLD-DONE draw=%d mapped=%d\n", draw_count, mapped);
    fflush(stdout);
    gtk_main_quit();
    return G_SOURCE_REMOVE;
}

int main(int argc, char **argv)
{
    GtkWidget *window, *box, *label, *area;
    GdkDisplay *display;
    const char *hold_env;
    guint hold = 20;

    printf("GTK3-BEFORE-INIT argc=%d\n", argc);
    fflush(stdout);

    if (!gtk_init_check(&argc, &argv)) {
        printf("GTK3-INIT-FAIL (gtk_init_check returned FALSE)\n");
        fflush(stdout);
        return 2;
    }

    display = gdk_display_get_default();
    printf("GTK3-INIT-OK display=%s type=%s\n",
           display ? gdk_display_get_name(display) : "(null)",
           display ? G_OBJECT_TYPE_NAME(display) : "(null)");
    fflush(stdout);

    window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "FerrumOS GTK3");
    gtk_window_set_default_size(GTK_WINDOW(window), 480, 240);
    gtk_window_set_decorated(GTK_WINDOW(window), FALSE);

    box = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
    gtk_container_add(GTK_CONTAINER(window), box);

    label = gtk_label_new("FerrumOS GTK3 native window");
    gtk_box_pack_start(GTK_BOX(box), label, FALSE, FALSE, 4);

    area = gtk_drawing_area_new();
    gtk_widget_set_size_request(area, 480, 200);
    gtk_box_pack_start(GTK_BOX(box), area, TRUE, TRUE, 0);
    g_signal_connect(area, "draw", G_CALLBACK(on_draw), NULL);

    g_signal_connect(window, "map-event", G_CALLBACK(on_map), NULL);
    g_signal_connect(window, "destroy", G_CALLBACK(gtk_main_quit), NULL);

    gtk_widget_show_all(window);
    printf("GTK3-SHOW-OK visible=%d\n", gtk_widget_get_visible(window));
    fflush(stdout);

    hold_env = g_getenv("GTK_HOLD");
    if (hold_env && *hold_env) {
        long v = strtol(hold_env, NULL, 10);
        if (v > 0 && v < 3600) {
            hold = (guint)v;
        }
    }
    g_timeout_add_seconds(hold, on_quit, NULL);
    gtk_main();

    printf("GTK3-MAIN-EXIT draw=%d mapped=%d\n", draw_count, mapped);
    fflush(stdout);
    return 0;
}
