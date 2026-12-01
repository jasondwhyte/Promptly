#include "my_application.h"

#include <flutter_linux/flutter_linux.h>
#ifdef GDK_WINDOWING_X11
#include <gdk/gdkx.h>
#endif

#include "flutter/generated_plugin_registrant.h"

struct _MyApplication {
  GtkApplication parent_instance;
  char** dart_entrypoint_arguments;
};

G_DEFINE_TYPE(MyApplication, my_application, GTK_TYPE_APPLICATION)

// Called when first Flutter frame received.
static void first_frame_cb(MyApplication* self, FlView* view) {
  gtk_widget_show(gtk_widget_get_toplevel(GTK_WIDGET(view)));
}

// Keeping the picture the size of the window when the screen scale changes.
//
// On Wayland, Flutter 3.50 draws the window through a subsurface and tells the
// compositor its pixel scale once, when it makes the subsurface. GTK 3 often
// makes the window at scale 1 and only moves to the screen's real scale (2 on
// a HiDPI screen, or a fractionally scaled one) a moment later, and a window
// dragged to a screen with another scale changes too. Flutter then draws at the
// new size, but the compositor still shows what it draws at the old scale: on a
// 2x screen the app came out twice the size of its window and spilled out of
// the frame. This is https://github.com/flutter/flutter/issues/196476.
//
// Until Flutter fixes it, the subsurface is made again whenever the scale
// changes, which makes it at the new scale. Anything but Flutter's Wayland
// renderer (X11, a future Flutter that handles this itself) has no such widget,
// and this does nothing. Take it out once Flutter ships the fix.

// The class of the widget that owns the subsurface.
static const char kSubsurfaceRenderer[] = "FlViewRendererSubsurface";

// Set on the view while a rebuild is waiting for the main loop.
static const char kRebuildPending[] = "promptly-subsurface-rebuild-pending";

// Looks for the subsurface renderer in @widget and what is inside it.
static void find_subsurface_renderer(GtkWidget* widget, gpointer found) {
  GtkWidget** result = static_cast<GtkWidget**>(found);
  if (*result != nullptr) {
    return;
  }
  if (g_strcmp0(G_OBJECT_TYPE_NAME(widget), kSubsurfaceRenderer) == 0) {
    *result = widget;
    return;
  }
  if (GTK_IS_CONTAINER(widget)) {
    gtk_container_forall(GTK_CONTAINER(widget), find_subsurface_renderer,
                         found);
  }
}

// Makes the renderer's subsurface again, at the scale the window has now.
static gboolean rebuild_subsurface_cb(gpointer user_data) {
  GtkWidget* view = GTK_WIDGET(user_data);

  GtkWidget* renderer = nullptr;
  find_subsurface_renderer(view, &renderer);
  if (renderer != nullptr && gtk_widget_get_realized(renderer)) {
    // FlView starts the engine when the renderer is realized, and that must
    // happen once: keep it out of this realize, which only makes a new
    // subsurface.
    const GSignalMatchType match =
        static_cast<GSignalMatchType>(G_SIGNAL_MATCH_ID | G_SIGNAL_MATCH_DATA);
    const guint realize = g_signal_lookup("realize", GTK_TYPE_WIDGET);
    const guint blocked = g_signal_handlers_block_matched(
        renderer, match, realize, 0, nullptr, nullptr, view);

    // If that handler is not there, this Flutter starts its engine some other
    // way, and realizing the renderer again could start it twice: leave the
    // window as it is.
    if (blocked > 0) {
      const gboolean was_mapped = gtk_widget_get_mapped(renderer);
      // Unrealizing drops the subsurface, realizing makes a new one at the
      // current scale and asks Flutter for a frame to put in it.
      gtk_widget_unrealize(renderer);
      if (was_mapped) {
        gtk_widget_map(renderer);
      } else {
        gtk_widget_realize(renderer);
      }

      g_signal_handlers_unblock_matched(renderer, match, realize, 0, nullptr,
                                        nullptr, view);
    }
  }

  // Cleared last so a scale change announced during the rebuild is not queued
  // again.
  g_object_set_data(G_OBJECT(view), kRebuildPending, nullptr);
  return G_SOURCE_REMOVE;
}

// Called when the scale of the window changes.
static void scale_factor_changed_cb(GObject* view,
                                    GParamSpec* pspec,
                                    gpointer user_data) {
  if (g_object_get_data(view, kRebuildPending) != nullptr) {
    return;
  }
  g_object_set_data(view, kRebuildPending, GINT_TO_POINTER(1));
  // Wait for the main loop: GTK is still in the middle of the change.
  g_idle_add_full(G_PRIORITY_DEFAULT_IDLE, rebuild_subsurface_cb,
                  g_object_ref(view), g_object_unref);
}

// Implements GApplication::activate.
static void my_application_activate(GApplication* application) {
  MyApplication* self = MY_APPLICATION(application);
  GtkWindow* window =
      GTK_WINDOW(gtk_application_window_new(GTK_APPLICATION(application)));

  // Use a header bar when running in GNOME as this is the common style used
  // by applications and is the setup most users will be using (e.g. Ubuntu
  // desktop).
  // If running on X and not using GNOME then just use a traditional title bar
  // in case the window manager does more exotic layout, e.g. tiling.
  // If running on Wayland assume the header bar will work (may need changing
  // if future cases occur).
  gboolean use_header_bar = TRUE;
#ifdef GDK_WINDOWING_X11
  GdkScreen* screen = gtk_window_get_screen(window);
  if (GDK_IS_X11_SCREEN(screen)) {
    const gchar* wm_name = gdk_x11_screen_get_window_manager_name(screen);
    if (g_strcmp0(wm_name, "GNOME Shell") != 0) {
      use_header_bar = FALSE;
    }
  }
#endif
  if (use_header_bar) {
    GtkHeaderBar* header_bar = GTK_HEADER_BAR(gtk_header_bar_new());
    gtk_widget_show(GTK_WIDGET(header_bar));
    gtk_header_bar_set_title(header_bar, "Promptly");
    gtk_header_bar_set_show_close_button(header_bar, TRUE);
    gtk_window_set_titlebar(window, GTK_WIDGET(header_bar));
  } else {
    gtk_window_set_title(window, "Promptly");
  }

  gtk_window_set_default_size(window, 1280, 720);

  // The window icon. An installed copy has it in the icon theme under the
  // name the desktop file uses; a bundle run from anywhere finds the same
  // picture next to the executable, in the app's assets.
  gtk_window_set_icon_name(window, "dev.promptly.promptly");
  g_autofree gchar* exe = g_file_read_link("/proc/self/exe", nullptr);
  if (exe != nullptr) {
    g_autofree gchar* dir = g_path_get_dirname(exe);
    g_autofree gchar* icon = g_build_filename(
        dir, "data", "flutter_assets", "assets", "icon", "promptly.png", nullptr);
    g_autoptr(GdkPixbuf) full = gdk_pixbuf_new_from_file(icon, nullptr);
    if (full != nullptr) {
      // X11 drops a single icon above 256 px as too large a request, so
      // offer the usual sizes and let the desktop pick.
      GList* icons = nullptr;
      const int sizes[] = {256, 128, 64, 48, 32, 16};
      for (int size : sizes) {
        icons = g_list_append(
            icons, gdk_pixbuf_scale_simple(full, size, size, GDK_INTERP_BILINEAR));
      }
      gtk_window_set_icon_list(window, icons);
      g_list_free_full(icons, g_object_unref);
    }
  }

  g_autoptr(FlDartProject) project = fl_dart_project_new();
  fl_dart_project_set_dart_entrypoint_arguments(
      project, self->dart_entrypoint_arguments);

  FlView* view = fl_view_new(project);
  GdkRGBA background_color;
  // Background defaults to black, override it here if necessary, e.g. #00000000
  // for transparent.
  gdk_rgba_parse(&background_color, "#000000");
  fl_view_set_background_color(view, &background_color);
  gtk_widget_show(GTK_WIDGET(view));
  gtk_container_add(GTK_CONTAINER(window), GTK_WIDGET(view));

  // Show the window when Flutter renders.
  // Requires the view to be realized so we can start rendering.
  g_signal_connect_swapped(view, "first-frame", G_CALLBACK(first_frame_cb),
                           self);
  gtk_widget_realize(GTK_WIDGET(view));
  g_signal_connect(view, "notify::scale-factor",
                   G_CALLBACK(scale_factor_changed_cb), nullptr);

  fl_register_plugins(FL_PLUGIN_REGISTRY(view));

  gtk_widget_grab_focus(GTK_WIDGET(view));
}

// Implements GApplication::local_command_line.
static gboolean my_application_local_command_line(GApplication* application,
                                                  gchar*** arguments,
                                                  int* exit_status) {
  MyApplication* self = MY_APPLICATION(application);
  // Strip out the first argument as it is the binary name.
  self->dart_entrypoint_arguments = g_strdupv(*arguments + 1);

  g_autoptr(GError) error = nullptr;
  if (!g_application_register(application, nullptr, &error)) {
    g_warning("Failed to register: %s", error->message);
    *exit_status = 1;
    return TRUE;
  }

  g_application_activate(application);
  *exit_status = 0;

  return TRUE;
}

// Implements GApplication::startup.
static void my_application_startup(GApplication* application) {
  // MyApplication* self = MY_APPLICATION(object);

  // Perform any actions required at application startup.

  G_APPLICATION_CLASS(my_application_parent_class)->startup(application);
}

// Implements GApplication::shutdown.
static void my_application_shutdown(GApplication* application) {
  // MyApplication* self = MY_APPLICATION(object);

  // Perform any actions required at application shutdown.

  G_APPLICATION_CLASS(my_application_parent_class)->shutdown(application);
}

// Implements GObject::dispose.
static void my_application_dispose(GObject* object) {
  MyApplication* self = MY_APPLICATION(object);
  g_clear_pointer(&self->dart_entrypoint_arguments, g_strfreev);
  G_OBJECT_CLASS(my_application_parent_class)->dispose(object);
}

static void my_application_class_init(MyApplicationClass* klass) {
  G_APPLICATION_CLASS(klass)->activate = my_application_activate;
  G_APPLICATION_CLASS(klass)->local_command_line =
      my_application_local_command_line;
  G_APPLICATION_CLASS(klass)->startup = my_application_startup;
  G_APPLICATION_CLASS(klass)->shutdown = my_application_shutdown;
  G_OBJECT_CLASS(klass)->dispose = my_application_dispose;
}

static void my_application_init(MyApplication* self) {}

MyApplication* my_application_new() {
  // Set the program name to the application ID, which helps various systems
  // like GTK and desktop environments map this running application to its
  // corresponding .desktop file. This ensures better integration by allowing
  // the application to be recognized beyond its binary name.
  g_set_prgname(APPLICATION_ID);

  return MY_APPLICATION(g_object_new(my_application_get_type(),
                                     "application-id", APPLICATION_ID, "flags",
                                     G_APPLICATION_NON_UNIQUE, nullptr));
}
