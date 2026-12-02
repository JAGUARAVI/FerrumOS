/* FerrumOS GTK session shell (GTK3, Linux ABI).
 *
 * This is the smallest real GTK desktop session: a top panel, a clock, a
 * settings dialog and a drawing area that changes colour on keyboard input.
 * It is deliberately not a GNOME Shell clone; it is the closest GTK session
 * this tree can ship until Mutter/Clutter/EGL/GBM and the GNOME session
 * services exist.  The gate starts it inside Sway/Weston and proves a mapped
 * toplevel, QMP pixels and input delivery.
 *
 * Markers:
 *   DE-SESSION-INIT-OK backend=wayland
 *   DE-SESSION-ENV XDG_... uid=N gid=N
 *   DE-SESSION-MAP-OK WxH
 *   DE-SESSION-DRAW-OK n WxH state=N
 *   DE-SESSION-KEY keyval=N name=...
 *   DE-SESSION-BUTTON button=N
 *   DE-SESSION-SETTINGS-OPEN
 *   DE-SESSION-EXIT
 */
#include <gtk/gtk.h>
#include <gdk/gdkwayland.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdarg.h>
#include <unistd.h>

static GtkWidget *drawing;
static GtkWidget *window;
static int draws;
static int state;
/* No implicit self-exit: the display-manager gate ends the session with its
 * own 'q' binding.  `DE_SESSION_HOLD=N` is an explicit safety bound for the
 * standalone DE gate's first run, not a default session lifetime. */
static int hold_seconds = 0;
static guint quit_timer;
static int repaint_ticks;
static void on_settings_clicked(GtkButton *b, gpointer data);
static gboolean force_repaint(gpointer data);

static void logline(const char *fmt, ...) {
    va_list ap;
    va_start(ap, fmt);
    vprintf(fmt, ap);
    va_end(ap);
    putchar('\n');
    fflush(stdout);
}

static gboolean on_draw(GtkWidget *w, cairo_t *cr, gpointer data) {
    (void)w; (void)data;
    int width = gtk_widget_get_allocated_width(drawing);
    int height = gtk_widget_get_allocated_height(drawing);
    if (width < 2) width = 2;
    if (height < 2) height = 2;
    /* Two large flat quadrants plus a white band are stable QMP targets. */
    if (state == 0) {
        cairo_set_source_rgb(cr, 0.18, 0.49, 0.20); /* green */
    } else {
        cairo_set_source_rgb(cr, 0.80, 0.18, 0.18); /* red */
    }
    cairo_rectangle(cr, 0, 0, width / 2, height);
    cairo_fill(cr);
    if (state == 0) {
        cairo_set_source_rgb(cr, 0.08, 0.40, 0.75); /* blue */
    } else {
        cairo_set_source_rgb(cr, 0.90, 0.75, 0.10); /* yellow */
    }
    cairo_rectangle(cr, width / 2, 0, width - width / 2, height);
    cairo_fill(cr);
    cairo_set_source_rgb(cr, 0.95, 0.95, 0.95);
    cairo_rectangle(cr, 0, height * 2 / 5, width, height / 6);
    cairo_fill(cr);
    cairo_set_source_rgb(cr, 0.08, 0.09, 0.12);
    cairo_select_font_face(cr, "DejaVu Sans", CAIRO_FONT_SLANT_NORMAL,
                           CAIRO_FONT_WEIGHT_BOLD);
    cairo_set_font_size(cr, 28);
    cairo_move_to(cr, 24, height * 2 / 5 + height / 12 + 10);
    cairo_show_text(cr, "FERRUM GTK SESSION");
    draws++;
    logline("DE-SESSION-DRAW-OK %d %dx%d state=%d", draws, width, height, state);
    return FALSE;
}

static gboolean on_delete(GtkWidget *w, GdkEvent *e, gpointer data) {
    (void)w; (void)e; (void)data;
    gtk_main_quit();
    return FALSE;
}

static gboolean on_key(GtkWidget *w, GdkEventKey *e, gpointer data) {
    (void)w; (void)data;
    const char *name = e->keyval == GDK_KEY_q ? "q" :
                       e->keyval == GDK_KEY_c ? "c" :
                       e->keyval == GDK_KEY_s ? "s" :
                       e->keyval == GDK_KEY_Escape ? "Escape" : "other";
    logline("DE-SESSION-KEY keyval=%u name=%s", e->keyval, name);
    if (e->keyval == GDK_KEY_q || e->keyval == GDK_KEY_Escape) {
        gtk_main_quit();
        return TRUE;
    }
    if (e->keyval == GDK_KEY_c) {
        state = !state;
        gtk_widget_queue_draw(drawing);
        /* Commit the toggle deterministically: a nested compositor with a
         * software frame clock may not deliver the next GTK frame tick while
         * the gate is sampling pixels, and this client's contract is that
         * the key changes the visible frame immediately. */
        GdkWindow *gw = gtk_widget_get_window(drawing);
        if (gw)
            gdk_window_process_updates(gw, TRUE);
        repaint_ticks = 0;
        g_timeout_add(250, force_repaint, NULL);
        return TRUE;
    }
    if (e->keyval == GDK_KEY_s) {
        on_settings_clicked(NULL, NULL);
        return TRUE;
    }
    return FALSE;
}

static gboolean on_button(GtkWidget *w, GdkEventButton *e, gpointer data) {
    (void)w; (void)data;
    logline("DE-SESSION-BUTTON button=%u x=%.0f y=%.0f",
            e->button, e->x, e->y);
    return FALSE;
}

static void on_settings_clicked(GtkButton *b, gpointer data) {
    (void)b; (void)data;
    GtkWidget *dialog = gtk_dialog_new_with_buttons(
        "Settings", GTK_WINDOW(window),
        GTK_DIALOG_MODAL | GTK_DIALOG_DESTROY_WITH_PARENT,
        "_Close", GTK_RESPONSE_CLOSE, NULL);
    GtkWidget *label = gtk_label_new(
        "FerrumOS GTK session\n\n"
        "This is a GTK3 session, not GNOME Shell.\n"
        "GNOME Shell requires Mutter/Clutter, EGL/GBM,\n"
        "a session bus, portals and logind.");
    gtk_container_add(GTK_CONTAINER(gtk_dialog_get_content_area(GTK_DIALOG(dialog))),
                      label);
    gtk_widget_show_all(dialog);
    logline("DE-SESSION-SETTINGS-OPEN");
    gtk_dialog_run(GTK_DIALOG(dialog));
    gtk_widget_destroy(dialog);
}

static gboolean force_repaint(gpointer data) {
    (void)data;
    gtk_widget_queue_draw(drawing);
    GdkWindow *gw = gtk_widget_get_window(drawing);
    if (gw)
        gdk_window_process_updates(gw, TRUE);
    repaint_ticks++;
    /* Repeat for a few seconds: a nested software compositor can miss the
     * first map/redraw frame entirely on a loaded TCG host.  The client is a
     * test surface, not a desktop shell, so a bounded repaint burst is
     * preferable to a pixel assertion that races a frame clock. */
    return repaint_ticks < 24 ? G_SOURCE_CONTINUE : G_SOURCE_REMOVE;
}

static gboolean on_map(GtkWidget *w, GdkEvent *e, gpointer data) {
    (void)e; (void)data;
    int width = gtk_widget_get_allocated_width(w);
    int height = gtk_widget_get_allocated_height(w);
    logline("DE-SESSION-MAP-OK %dx%d", width, height);
    /* A nested software compositor can miss the first GTK frame if the
     * surface commits before its output frame clock is ready.  Queue a
     * bounded draw/commit burst after the map round trip. */
    repaint_ticks = 0;
    g_timeout_add(250, force_repaint, NULL);
    return FALSE;
}

static gboolean on_quit_timeout(gpointer data) {
    (void)data;
    logline("DE-SESSION-HOLD-DONE draws=%d", draws);
    gtk_main_quit();
    return G_SOURCE_REMOVE;
}

int main(int argc, char **argv) {
    const char *hold = getenv("DE_SESSION_HOLD");
    if (hold && *hold) hold_seconds = atoi(hold);
    if (hold_seconds < 0) hold_seconds = 0;
    logline("DE-SESSION-BEFORE-INIT argc=%d", argc);
    if (!gtk_init_check(&argc, &argv)) {
        logline("DE-SESSION-INIT-FAIL (gtk_init_check returned FALSE)");
        return 2;
    }
    GdkDisplay *display = gdk_display_get_default();
    if (!GDK_IS_WAYLAND_DISPLAY(display)) {
        logline("DE-SESSION-INIT-FAIL backend is not Wayland");
        return 2;
    }
    logline("DE-SESSION-INIT-OK backend=wayland");
    logline("DE-SESSION-ENV XDG_SESSION_TYPE=%s XDG_SESSION_ID=%s "
            "XDG_SESSION_DESKTOP=%s XDG_CURRENT_DESKTOP=%s "
            "XDG_RUNTIME_DIR=%s WAYLAND_DISPLAY=%s uid=%u gid=%u",
            getenv("XDG_SESSION_TYPE") ? getenv("XDG_SESSION_TYPE") : "",
            getenv("XDG_SESSION_ID") ? getenv("XDG_SESSION_ID") : "",
            getenv("XDG_SESSION_DESKTOP") ? getenv("XDG_SESSION_DESKTOP") : "",
            getenv("XDG_CURRENT_DESKTOP") ? getenv("XDG_CURRENT_DESKTOP") : "",
            getenv("XDG_RUNTIME_DIR") ? getenv("XDG_RUNTIME_DIR") : "",
            getenv("WAYLAND_DISPLAY") ? getenv("WAYLAND_DISPLAY") : "",
            (unsigned)getuid(), (unsigned)getgid());

    window = gtk_window_new(GTK_WINDOW_TOPLEVEL);
    gtk_window_set_title(GTK_WINDOW(window), "Ferrum GTK Session");
    gtk_window_set_default_size(GTK_WINDOW(window), 800, 500);
    g_signal_connect(window, "delete-event", G_CALLBACK(on_delete), NULL);
    g_signal_connect(window, "key-press-event", G_CALLBACK(on_key), NULL);
    g_signal_connect(window, "button-press-event", G_CALLBACK(on_button), NULL);
    g_signal_connect(window, "map-event", G_CALLBACK(on_map), NULL);

    GtkWidget *vbox = gtk_box_new(GTK_ORIENTATION_VERTICAL, 0);
    gtk_container_add(GTK_CONTAINER(window), vbox);

    GtkWidget *panel = gtk_box_new(GTK_ORIENTATION_HORIZONTAL, 8);
    gtk_widget_set_size_request(panel, -1, 44);
    gtk_widget_set_margin_start(panel, 8);
    gtk_widget_set_margin_end(panel, 8);
    GtkWidget *title = gtk_label_new(NULL);
    gtk_label_set_markup(GTK_LABEL(title),
                         "<b>FERRUM</b>  GTK session");
    gtk_box_pack_start(GTK_BOX(panel), title, FALSE, FALSE, 0);
    GtkWidget *spacer = gtk_label_new("");
    gtk_box_pack_start(GTK_BOX(panel), spacer, TRUE, TRUE, 0);
    GtkWidget *settings = gtk_button_new_with_label("Settings");
    g_signal_connect(settings, "clicked",
                     G_CALLBACK(on_settings_clicked), NULL);
    gtk_box_pack_start(GTK_BOX(panel), settings, FALSE, FALSE, 0);
    gtk_box_pack_start(GTK_BOX(vbox), panel, FALSE, FALSE, 0);

    drawing = gtk_drawing_area_new();
    gtk_widget_set_hexpand(drawing, TRUE);
    gtk_widget_set_vexpand(drawing, TRUE);
    g_signal_connect(drawing, "draw", G_CALLBACK(on_draw), NULL);
    gtk_box_pack_start(GTK_BOX(vbox), drawing, TRUE, TRUE, 0);

    gtk_widget_show_all(window);
    if (getenv("DE_SESSION_FULLSCREEN"))
        gtk_window_fullscreen(GTK_WINDOW(window));
    if (hold_seconds > 0)
        quit_timer = g_timeout_add_seconds((guint)hold_seconds, on_quit_timeout, NULL);
    (void)quit_timer;
    gtk_main();
    logline("DE-SESSION-EXIT draws=%d", draws);
    return 0;
}
