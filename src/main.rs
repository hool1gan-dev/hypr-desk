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
    provider.load_from_string(
        r#"
        @define-color desk_theme_surface_container #1e1e1e;
        @define-color desk_theme_outline rgba(255, 255, 255, 0.16);

        window.hypr-desk {
            background: transparent;
        }
        window.desk-menu-window {
            background: transparent;
        }
        window.desk-toast-window {
            background: transparent;
        }
        .desk-item {
            background: transparent;
            border-radius: 8px;
        }
        .desk-item.selected {
            background-color: rgba(53, 132, 228, 0.38);
            box-shadow: inset 0 0 0 1px rgba(153, 193, 241, 0.85);
        }
        .desk-item.folder-drop-armed {
            background-color: rgba(53, 132, 228, 0.24);
            box-shadow: inset 0 0 0 2px rgba(153, 193, 241, 0.95);
            transition: box-shadow 120ms ease-in-out, background-color 120ms ease-in-out;
        }
        .desk-item.folder-drop-armed.folder-drop-pulse {
            box-shadow: inset 0 0 0 5px rgba(255, 255, 255, 0.72);
        }
        .desk-item.dragging {
            opacity: 0.75;
        }
        .desk-label {
            color: #ffffff;
            text-shadow: 0 1px 2px rgba(0, 0, 0, 0.95);
        }
        .desk-page-indicator {
            background-color: rgba(20, 20, 20, 0.78);
            color: #ffffff;
            border-radius: 6px;
            padding: 3px 8px;
            font-size: 11px;
        }
        .desk-tooltip {
            background-color: rgba(18, 18, 18, 0.97);
            color: #ffffff;
            border: 1px solid rgba(255, 255, 255, 0.16);
            border-radius: 6px;
            padding: 4px 8px;
            box-shadow: 0 4px 12px rgba(0, 0, 0, 0.5);
            font-size: 12px;
        }
        .desk-toast {
            background-color: rgba(20, 20, 20, 0.96);
            border: 1px solid rgba(255, 255, 255, 0.16);
            border-radius: 8px;
            padding: 10px 14px;
            box-shadow: 0 6px 20px rgba(0, 0, 0, 0.55);
        }
        .desk-toast label {
            color: #ffffff;
            font-size: 12px;
        }
        .desk-toast progressbar {
            min-height: 5px;
        }
        .desk-toast progressbar trough {
            min-height: 5px;
            border-radius: 3px;
            background-color: rgba(255, 255, 255, 0.16);
        }
        .desk-toast progressbar progress {
            min-height: 5px;
            border-radius: 3px;
            background-color: #3584e4;
        }
        .desk-toast-cancel {
            padding: 2px 8px;
            min-height: 20px;
            font-size: 11px;
        }
        .desk-rename-surface {
            background-color: rgba(30, 30, 30, 0.42);
            backdrop-filter: blur(24px);
            border-radius: 6px;
            box-shadow: inset 0 0 0 1px rgba(255, 255, 255, 0.22);
        }
        .desk-rename-surface.error {
            box-shadow: inset 0 0 0 1px #ff6b6b;
        }
        .desk-rename-entry {
            background-color: transparent;
            background-image: none;
            color: #ffffff;
            caret-color: #ffffff;
            border: none;
            border-radius: 0;
            box-shadow: none;
            outline: none;
            font-size: 12pt;
            line-height: 1.05;
            min-height: 0;
            padding: 0;
        }
        .desk-rename-entry > text {
            background-color: transparent;
            background-image: none;
            color: #ffffff;
        }
        .desk-rename-entry selection {
            background-color: rgba(53, 132, 228, 0.38);
            color: #ffffff;
        }
        .desk-rename-scroll {
            background-color: transparent;
        }
        .desk-rename-scroll viewport {
            background-color: transparent;
        }
        .desk-rename-scroll scrollbar {
            min-width: 0;
            min-height: 0;
        }
        .desk-rename-scroll scrollbar > range > trough > slider {
            min-height: 0;
            margin: 0;
            border: 0;
        }
        .desk-item.renaming,
        .desk-item.renaming:hover,
        .desk-item.renaming.selected {
            background-color: transparent;
            box-shadow: none;
        }
        .desk-rename-error {
            color: #ffb4ab;
            font-size: 12pt;
            line-height: 1.05;
        }
        .desk-open-with,
        .desk-open-with row {
            background-color: transparent;
        }
        .desk-menu-scrim {
            background-color: transparent;
        }
        .desk-menu {
            background-color: rgba(30, 30, 30, 0.97);
            border: 1px solid rgba(255, 255, 255, 0.16);
            border-radius: 8px;
            padding: 6px;
            box-shadow: 0 6px 24px rgba(0, 0, 0, 0.5);
        }
        .desk-menu label {
            color: #f2f2f2;
        }
        .desk-menu button.desk-menu-item {
            background-color: transparent;
            background-image: none;
            border: none;
            border-radius: 5px;
            box-shadow: none;
            padding: 5px 10px;
            min-height: 24px;
        }
        .desk-menu button.desk-menu-item:hover {
            background-color: rgba(255, 255, 255, 0.13);
        }
        .desk-menu .desk-menu-heading {
            color: #a8a8a8;
            font-size: 11px;
            padding: 4px 10px;
        }
        .desk-menu .desk-menu-arrow {
            color: #d0d0d0;
        }
        .desk-menu .desk-menu-separator {
            background-color: rgba(255, 255, 255, 0.14);
            min-height: 1px;
            margin: 4px 6px;
        }
        .desk-menu .dim-label {
            color: #a8a8a8;
            font-size: 11px;
        }
        .desk-launcher-exec {
            font-family: monospace;
            font-size: 11px;
            color: #ffd8a8;
        }
        window.desk-preview-window {
            background: transparent;
        }
        .desk-preview-scrim {
            background-color: rgba(0, 0, 0, 0.58);
        }
        .desk-preview {
            background-color: alpha(@desk_theme_surface_container, 0.97);
            border: 1px solid @desk_theme_outline;
            border-radius: 12px;
            padding: 12px;
            box-shadow: 0 12px 48px rgba(0, 0, 0, 0.55);
        }
        .desk-preview-title {
            color: @desk_theme_on_surface;
            font-size: 15px;
            font-weight: 600;
        }
        .desk-preview-meta {
            color: @desk_theme_on_surface_variant;
            font-size: 11px;
        }
        .desk-preview-stage {
            background-color: alpha(@desk_theme_on_surface, 0.04);
            border-radius: 8px;
        }
        .desk-preview-text {
            color: @desk_theme_on_surface;
            font-family: monospace;
            font-size: 12px;
        }
        .desk-preview-text text {
            background-color: transparent;
            color: @desk_theme_on_surface;
        }
        .desk-preview-text selection {
            background-color: alpha(@desk_theme_primary, 0.35);
            color: @desk_theme_on_surface;
        }
        .desk-preview-fallback {
            color: @desk_theme_on_surface_variant;
            font-size: 12px;
        }
        .desk-preview-hint {
            color: @desk_theme_on_surface_variant;
            font-size: 11px;
        }
        .desk-preview-button {
            border-radius: 6px;
        }
        "#,
    );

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
