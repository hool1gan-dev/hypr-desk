mod model;
mod persist;
mod state;
mod theme;
mod thumbnails;
mod transfer;
mod trust;
mod view;

use std::cell::RefCell;
use std::rc::Rc;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use state::AppState;
use view::DesktopView;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn limit_malloc_arenas() {
    // Thumbnail workers are long-lived and would otherwise each keep a glibc
    // arena holding freed preview-size decode buffers. One arena keeps RSS near
    // the idle baseline without changing worker behaviour.
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 1);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn limit_malloc_arenas() {}

fn main() -> glib::ExitCode {
    limit_malloc_arenas();
    let app = gtk::Application::builder()
        .application_id("dev.hyprdesk.HyprDesk")
        .flags(gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();

    let state = AppState::new();
    let theme_handle = Rc::new(RefCell::new(None));

    {
        let state = Rc::clone(&state);
        let theme_handle = Rc::clone(&theme_handle);
        app.connect_startup(move |app| {
            load_css();
            *theme_handle.borrow_mut() = theme::install();
            theme::ensure_icon_theme();
            state.register_actions(app);
            {
                let settings = state.settings.borrow();
                println!(
                    "hypr-desk: settings icon_size={} label_font_size={} grid_padding={} show_hidden={} sort={:?} monitors={:?}",
                    settings.icon_size,
                    settings.label_font_size,
                    settings.grid_padding,
                    settings.show_hidden,
                    settings.sort,
                    settings.monitors
                );
            }
            state.start(app);
            state.model.start();
        });
    }

    {
        let state = Rc::clone(&state);
        app.connect_activate(move |app| {
            if !state.is_started() {
                state.start(app);
            }
            state.sync_monitors();
        });
    }

    {
        let state = Rc::clone(&state);
        app.connect_command_line(move |app, command_line| {
            state.handle_command_line(app, command_line)
        });
    }

    {
        let state = Rc::clone(&state);
        app.connect_shutdown(move |_| state.shutdown());
    }

    let exit_code = app.run();
    drop(theme_handle);
    exit_code
}

fn load_css() {
    let provider = gtk::CssProvider::new();
    provider.load_from_string(include_str!("../assets/default.css"));

    if let Some(display) = gdk::Display::default() {
        gtk::style_context_add_provider_for_display(
            &display,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

pub(crate) fn build_window(
    app: &gtk::Application,
    state: &Rc<AppState>,
    monitor: &gdk::Monitor,
    monitor_name: String,
) {
    if !gtk4_layer_shell::is_supported() {
        eprintln!("hypr-desk: fatal: compositor does not support wlr-layer-shell");
        std::process::exit(1);
    }

    let geometry = monitor.geometry();
    println!(
        "hypr-desk: monitor={} geometry={}x{}+{}+{} scale={}",
        monitor_name,
        geometry.width(),
        geometry.height(),
        geometry.x(),
        geometry.y(),
        monitor.scale_factor(),
    );

    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("hypr-desk")
        .decorated(false)
        .build();
    window.add_css_class("hypr-desk");

    // Layer-shell setup must happen before the window is realized.
    window.init_layer_shell();
    window.set_layer(Layer::Bottom);
    window.set_namespace(Some("hypr-desk"));
    window.set_monitor(Some(monitor));
    window.set_keyboard_mode(KeyboardMode::OnDemand);
    window.set_exclusive_zone(0);
    for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
        window.set_anchor(edge, true);
    }

    let desktop_view = DesktopView::create(
        state.model.clone(),
        state.settings.clone(),
        state.persistence.clone(),
        state.transfers.clone(),
        state.trust.clone(),
        state.thumbnails.clone(),
        Rc::downgrade(state),
        monitor_name.clone(),
        monitor.clone(),
    );
    window.set_child(Some(&desktop_view.root));
    state.attach_view(monitor_name, window.clone(), desktop_view, monitor.clone());

    window.present();
    println!("hypr-desk: layer surface presented");
}
