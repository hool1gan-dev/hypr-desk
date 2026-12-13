use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::Duration;

use gtk::gdk;
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;

use crate::model::{DesktopModel, desktop_dir};
use crate::persist::{CleanupAlignment, Monitors, Persistence, Settings, SortDirection, SortMode};
use crate::thumbnails::ThumbnailService;
use crate::transfer::TransferManager;
use crate::trust::TrustStore;
use crate::view::DesktopView;

struct WindowEntry {
    window: gtk::ApplicationWindow,
    monitor: gdk::Monitor,
}

pub struct AppState {
    pub settings: Rc<RefCell<Settings>>,
    pub model: Rc<DesktopModel>,
    pub persistence: Rc<Persistence>,
    pub transfers: Rc<TransferManager>,
    pub trust: Rc<TrustStore>,
    pub thumbnails: Rc<ThumbnailService>,
    appearance: RefCell<Option<gtk::CssProvider>>,
    app: RefCell<Option<gtk::Application>>,
    views: RefCell<HashMap<String, Rc<DesktopView>>>,
    windows: RefCell<HashMap<String, WindowEntry>>,
    config_monitor: RefCell<Option<gio::FileMonitor>>,
    config_reload_source: RefCell<Option<glib::SourceId>>,
    icon_theme_source: RefCell<Option<glib::SourceId>>,
    icon_theme_monitors: RefCell<Vec<gio::FileMonitor>>,
    icon_theme_monitor_dir: RefCell<Option<std::path::PathBuf>>,
    monitors_model: RefCell<Option<gio::ListModel>>,
}

impl AppState {
    pub fn new() -> Rc<Self> {
        let (persistence, settings) = Persistence::new();
        let model = DesktopModel::new(desktop_dir());
        Rc::new(Self {
            settings: Rc::new(RefCell::new(settings)),
            model,
            persistence,
            transfers: TransferManager::new(),
            trust: TrustStore::new(),
            thumbnails: ThumbnailService::new(),
            appearance: RefCell::new(None),
            app: RefCell::new(None),
            views: RefCell::new(HashMap::new()),
            windows: RefCell::new(HashMap::new()),
            config_monitor: RefCell::new(None),
            config_reload_source: RefCell::new(None),
            icon_theme_source: RefCell::new(None),
            icon_theme_monitors: RefCell::new(Vec::new()),
            icon_theme_monitor_dir: RefCell::new(None),
            monitors_model: RefCell::new(None),
        })
    }

    pub fn is_started(&self) -> bool {
        self.app.borrow().is_some()
    }

    pub fn start(self: &Rc<Self>, app: &gtk::Application) {
        *self.app.borrow_mut() = Some(app.clone());
        if self.appearance.borrow().is_none() {
            let provider = gtk::CssProvider::new();
            if let Some(display) = gdk::Display::default() {
                gtk::style_context_add_provider_for_display(
                    &display,
                    &provider,
                    gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 2,
                );
            }
            *self.appearance.borrow_mut() = Some(provider);
        }
        self.apply_appearance();
        self.start_icon_theme_monitor();
        let weak = Rc::downgrade(self);
        self.persistence.set_error_sink(Rc::new(move |message| {
            if let Some(state) = weak.upgrade() {
                for view in state.views.borrow().values() {
                    view.show_error("Settings not saved", &message);
                }
            }
        }));
        self.install_config_monitor();
    }

    pub fn attach_view(
        &self,
        monitor_name: String,
        window: gtk::ApplicationWindow,
        view: Rc<DesktopView>,
        monitor: gdk::Monitor,
    ) {
        self.windows
            .borrow_mut()
            .insert(monitor_name.clone(), WindowEntry { window, monitor });
        self.views.borrow_mut().insert(monitor_name, view);
    }

    pub fn sync_monitors(self: &Rc<Self>) {
        let Some(display) = gdk::Display::default() else {
            return;
        };
        self.watch_monitor_model(&display);

        let Some(app) = self.app.borrow().clone() else {
            return;
        };
        let all = monitor_list(&display);
        let desired_names = {
            let settings = self.settings.borrow();
            selected_monitors(&all, &settings.monitors)
        };

        let mut used = HashSet::new();
        let mut desired = Vec::new();
        for (index, monitor) in desired_names.into_iter().enumerate() {
            let name = monitor_name(
                monitor
                    .connector()
                    .as_ref()
                    .map(|connector| connector.as_str()),
                index,
                &mut used,
            );
            desired.push((name, monitor));
        }

        for (name, monitor) in &desired {
            let replaced = match self.windows.borrow().get(name) {
                Some(entry) => entry.monitor != *monitor,
                None => false,
            };
            if replaced {
                if let Some(entry) = self.windows.borrow_mut().remove(name) {
                    entry.window.close();
                }
                if let Some(view) = self.views.borrow_mut().remove(name) {
                    view.teardown();
                }
            }
            if !self.windows.borrow().contains_key(name) {
                crate::build_window(&app, self, monitor, name.clone());
            }
        }

        let desired_names: HashSet<&str> = desired.iter().map(|(name, _)| name.as_str()).collect();
        let stale: Vec<String> = self
            .windows
            .borrow()
            .keys()
            .filter(|name| !desired_names.contains(name.as_str()))
            .cloned()
            .collect();
        for name in stale {
            if let Some(entry) = self.windows.borrow_mut().remove(&name) {
                entry.window.close();
            }
            if let Some(view) = self.views.borrow_mut().remove(&name) {
                view.teardown();
            }
        }
    }

    fn watch_monitor_model(self: &Rc<Self>, display: &gdk::Display) {
        if self.monitors_model.borrow().is_some() {
            return;
        }
        let model = display.monitors();
        let weak = Rc::downgrade(self);
        model.connect_items_changed(move |_, _, _, _| {
            if let Some(state) = weak.upgrade() {
                state.sync_monitors();
            }
        });
        *self.monitors_model.borrow_mut() = Some(model);
    }

    fn install_config_monitor(self: &Rc<Self>) {
        let Some(parent) = self.persistence.config_path().parent() else {
            return;
        };
        let directory = gio::File::for_path(parent);
        match directory.monitor_directory(gio::FileMonitorFlags::NONE, None::<&gio::Cancellable>) {
            Ok(monitor) => {
                let weak = Rc::downgrade(self);
                monitor.connect_changed(move |_, file, _, _| {
                    let is_config = file
                        .basename()
                        .map(|name| name == std::path::Path::new("config.toml"))
                        .unwrap_or(false);
                    if !is_config {
                        return;
                    }
                    if let Some(state) = weak.upgrade() {
                        state.schedule_config_reload();
                    }
                });
                *self.config_monitor.borrow_mut() = Some(monitor);
            }
            Err(err) => {
                eprintln!(
                    "hypr-desk: cannot watch config directory {}: {err}",
                    parent.display()
                );
            }
        }
    }

    fn schedule_config_reload(self: &Rc<Self>) {
        if let Some(source) = self.config_reload_source.borrow_mut().take() {
            source.remove();
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(200), move || {
            let Some(state) = weak.upgrade() else {
                return;
            };
            *state.config_reload_source.borrow_mut() = None;
            state.reload_config();
        });
        *self.config_reload_source.borrow_mut() = Some(id);
    }

    fn apply_appearance(&self) {
        let settings = self.settings.borrow();
        let background_alpha = (100 - settings.menu_transparency) as f64 / 100.0;
        let border_alpha = settings.menu_border_opacity as f64 / 100.0;
        let preview_dim = settings.preview_dim as f64 / 100.0;
        let css = format!(
            ".desk-menu {{\n  background-color: alpha(@desk_theme_surface_container, {background_alpha:.3});\n  border-width: {}px;\n  border-style: solid;\n  border-color: alpha(@desk_theme_outline, {border_alpha:.3});\n}}\n.desk-rename-entry, .desk-rename-error {{\n  font-size: {}pt;\n}}\n.desk-preview-scrim {{\n  background-color: rgba(0, 0, 0, {preview_dim:.3});\n}}\n",
            settings.menu_border_width, settings.label_font_size
        );
        if let Some(provider) = self.appearance.borrow().as_ref() {
            provider.load_from_string(&css);
        }
    }

    fn reload_config(self: &Rc<Self>) {
        let Some(mut config) = self.persistence.reload_config() else {
            return;
        };
        config.normalize();

        let previous_monitors = {
            let mut settings = self.settings.borrow_mut();
            let previous_config = settings.config();
            if previous_config == config {
                return;
            }
            let previous_monitors = settings.monitors.clone();
            settings.icon_size = config.icon_size;
            settings.label_font_size = config.label_font_size;
            settings.show_hidden = config.show_hidden;
            settings.sort = config.sort;
            settings.sort_direction = config.sort_direction;
            settings.auto_cleanup = config.auto_cleanup;
            settings.monitors = config.monitors;
            settings.grid_padding = config.grid_padding;
            settings.menu_transparency = config.menu_transparency;
            settings.preview_dim = config.preview_dim;
            settings.preview_max_width = config.preview_max_width;
            settings.preview_max_height = config.preview_max_height;
            settings.menu_border_opacity = config.menu_border_opacity;
            settings.menu_border_width = config.menu_border_width;
            settings.selection_padding = config.selection_padding;
            settings.name_max_chars = config.name_max_chars;
            settings.name_ellipsis = config.name_ellipsis;
            settings.cleanup_alignment = config.cleanup_alignment;
            settings.label_min_icon_size = config.label_min_icon_size;
            settings.hide_labels = config.hide_labels;
            previous_monitors
        };

        self.apply_appearance();
        let monitors_changed = previous_monitors != self.settings.borrow().monitors;
        if monitors_changed {
            self.sync_monitors();
        }
        self.refresh_views();
        println!("hypr-desk: reloaded config.toml");
    }

    fn refresh_views(&self) {
        for view in self.views.borrow().values() {
            view.refresh();
        }
    }

    pub fn schedule_icon_theme_refresh(self: &Rc<Self>) {
        if let Some(id) = self.icon_theme_source.borrow_mut().take() {
            id.remove();
        }
        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(std::time::Duration::from_millis(150), move || {
            let Some(state) = weak.upgrade() else {
                return;
            };
            *state.icon_theme_source.borrow_mut() = None;
            crate::theme::ensure_icon_theme();
            for view in state.views.borrow().values() {
                view.refresh_icon_theme();
            }
            state.retarget_icon_theme_monitor();
        });
        *self.icon_theme_source.borrow_mut() = Some(id);
    }

    fn start_icon_theme_monitor(self: &Rc<Self>) {
        let Some(cache) = crate::theme::icon_theme_cache_path() else {
            return;
        };
        let Some(dir) = cache.parent().map(std::path::Path::to_path_buf) else {
            return;
        };
        self.install_icon_theme_monitor(dir);
    }

    fn install_icon_theme_monitor(self: &Rc<Self>, dir: std::path::PathBuf) {
        if self.icon_theme_monitor_dir.borrow().as_ref() == Some(&dir) {
            return;
        }
        self.icon_theme_monitors.borrow_mut().clear();
        let file = gio::File::for_path(&dir);
        let monitor =
            match file.monitor_directory(gio::FileMonitorFlags::NONE, None::<&gio::Cancellable>) {
                Ok(monitor) => monitor,
                Err(err) => {
                    eprintln!(
                        "hypr-desk: cannot monitor icon theme {}: {err}",
                        dir.display()
                    );
                    return;
                }
            };
        let weak = Rc::downgrade(self);
        monitor.connect_changed(move |_, _, _, _| {
            if let Some(state) = weak.upgrade() {
                state.schedule_icon_theme_refresh();
            }
        });
        self.icon_theme_monitors.borrow_mut().push(monitor);
        *self.icon_theme_monitor_dir.borrow_mut() = Some(dir);
    }

    fn retarget_icon_theme_monitor(self: &Rc<Self>) {
        let Some(cache) = crate::theme::icon_theme_cache_path() else {
            return;
        };
        let Some(dir) = cache.parent().map(std::path::Path::to_path_buf) else {
            return;
        };
        if self.icon_theme_monitor_dir.borrow().as_ref() != Some(&dir) {
            self.install_icon_theme_monitor(dir);
        }
    }

    pub fn set_icon_size(&self, size: i32) {
        let size = Settings::clamp_icon_size(size);
        let config = {
            let mut settings = self.settings.borrow_mut();
            if settings.icon_size == size {
                return;
            }
            settings.icon_size = size;
            settings.config()
        };
        self.persistence.save_config_debounced(&config);
        self.refresh_views();
        println!("hypr-desk: icon size = {size}");
    }

    pub fn toggle_hidden(&self) -> bool {
        let (config, hidden) = {
            let mut settings = self.settings.borrow_mut();
            settings.show_hidden = !settings.show_hidden;
            (settings.config(), settings.show_hidden)
        };
        self.persistence.save_config_debounced(&config);
        self.refresh_views();
        println!("hypr-desk: show hidden = {hidden}");
        hidden
    }

    pub fn clean_up(&self) -> bool {
        let mut cleaned = false;
        for view in self.views.borrow().values() {
            view.clean_up();
            cleaned = true;
        }
        cleaned
    }

    pub fn set_cleanup_alignment(&self, alignment: CleanupAlignment) {
        let config = {
            let mut settings = self.settings.borrow_mut();
            settings.cleanup_alignment = alignment;
            settings.config()
        };
        self.persistence.save_config_debounced(&config);
        let views: Vec<Rc<DesktopView>> = self.views.borrow().values().cloned().collect();
        for view in views {
            view.clean_up();
        }
        println!("hypr-desk: cleanup alignment = {alignment:?}");
    }

    pub fn set_hide_labels(&self, hide: bool) {
        let config = {
            let mut settings = self.settings.borrow_mut();
            settings.hide_labels = hide;
            settings.config()
        };
        self.persistence.save_config_debounced(&config);
        self.refresh_views();
        println!("hypr-desk: hide labels = {hide}");
    }

    pub fn set_sort(&self, sort: SortMode) {
        let config = {
            let mut settings = self.settings.borrow_mut();
            settings.sort = sort;
            settings.config()
        };
        self.persistence.save_config_debounced(&config);
        let views: Vec<Rc<DesktopView>> = self.views.borrow().values().cloned().collect();
        for view in views {
            view.clean_up();
        }
        println!("hypr-desk: sort = {sort:?}");
    }

    pub fn set_sort_direction(&self, direction: SortDirection) {
        let config = {
            let mut settings = self.settings.borrow_mut();
            settings.sort_direction = direction;
            settings.config()
        };
        self.persistence.save_config_debounced(&config);
        let views: Vec<Rc<DesktopView>> = self.views.borrow().values().cloned().collect();
        for view in views {
            view.clean_up();
        }
    }

    pub fn migrate_rename(&self, old_name: &str, new_name: &str) {
        let positions = {
            let mut settings = self.settings.borrow_mut();
            for map in settings.positions.values_mut() {
                if let Some(position) = map.remove(old_name) {
                    map.insert(new_name.to_string(), position);
                }
            }
            settings.positions.clone()
        };
        self.persistence.save_layout_debounced(&positions);
        let views: Vec<Rc<DesktopView>> = self.views.borrow().values().cloned().collect();
        for view in views {
            view.note_rename(old_name, new_name);
        }
        println!("hypr-desk: renamed {old_name} -> {new_name}");
    }

    pub fn reload(&self) {
        self.model.reload();
    }

    pub fn flush(&self) {
        self.persistence.flush(&self.settings.borrow());
    }

    pub fn shutdown(&self) {
        if let Some(id) = self.icon_theme_source.borrow_mut().take() {
            id.remove();
        }
        self.icon_theme_monitors.borrow_mut().clear();
        self.icon_theme_monitor_dir.borrow_mut().take();
        self.flush();
        self.transfers.shutdown();
    }

    pub fn register_actions(self: &Rc<Self>, app: &gtk::Application) {
        let set_size = gio::SimpleAction::new("set-size", Some(glib::VariantTy::INT32));
        let state = Rc::clone(self);
        set_size.connect_activate(move |_, parameter| {
            if let Some(size) = parameter.and_then(|value| value.get::<i32>()) {
                state.set_icon_size(size);
            }
        });
        app.add_action(&set_size);

        let toggle_hidden = gio::SimpleAction::new("toggle-hidden", None);
        let state = Rc::clone(self);
        toggle_hidden.connect_activate(move |_, _| {
            state.toggle_hidden();
        });
        app.add_action(&toggle_hidden);

        let reload = gio::SimpleAction::new("reload", None);
        let state = Rc::clone(self);
        reload.connect_activate(move |_, _| state.reload());
        app.add_action(&reload);
    }

    pub fn handle_command_line(
        self: &Rc<Self>,
        app: &gtk::Application,
        command_line: &gio::ApplicationCommandLine,
    ) -> glib::ExitCode {
        let args: Vec<String> = command_line
            .arguments()
            .iter()
            .skip(1)
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();

        match args.as_slice() {
            [] => {
                app.activate();
                glib::ExitCode::SUCCESS
            }
            [command] if command == "toggle-hidden" => {
                let hidden = self.toggle_hidden();
                command_line.print_literal(if hidden {
                    "hidden files shown\n"
                } else {
                    "hidden files hidden\n"
                });
                app.activate();
                glib::ExitCode::SUCCESS
            }
            [command] if command == "reload" => {
                self.reload();
                command_line.print_literal("reloaded\n");
                app.activate();
                glib::ExitCode::SUCCESS
            }
            [command] if command == "clean-up" => {
                app.activate();
                if self.clean_up() {
                    command_line.print_literal("cleaned up\n");
                    glib::ExitCode::SUCCESS
                } else {
                    command_line.printerr_literal("hypr-desk: no desktop view\n");
                    glib::ExitCode::FAILURE
                }
            }
            [command, size] if command == "set-size" => match size.parse::<i32>() {
                Ok(size) => {
                    if !(crate::persist::MIN_ICON_SIZE..=crate::persist::MAX_ICON_SIZE)
                        .contains(&size)
                    {
                        let message = format!(
                            "hypr-desk: icon size must be {}-{}, got {size}\n",
                            crate::persist::MIN_ICON_SIZE,
                            crate::persist::MAX_ICON_SIZE
                        );
                        eprintln!("{}", message.trim_end());
                        command_line.printerr_literal(&message);
                        return glib::ExitCode::FAILURE;
                    }
                    self.set_icon_size(size);
                    command_line.print_literal(&format!("icon size = {size}\n"));
                    app.activate();
                    glib::ExitCode::SUCCESS
                }
                Err(_) => {
                    let message = format!("hypr-desk: invalid icon size: {size}\n");
                    eprintln!("{}", message.trim_end());
                    command_line.printerr_literal(&message);
                    glib::ExitCode::FAILURE
                }
            },
            _ => {
                let message = format!(
                    "usage: hypr-desk [toggle-hidden | set-size <{}..{}> | clean-up | reload]\n",
                    crate::persist::MIN_ICON_SIZE,
                    crate::persist::MAX_ICON_SIZE
                );
                eprintln!("{}", message.trim_end());
                command_line.printerr_literal(&message);
                glib::ExitCode::FAILURE
            }
        }
    }
}

fn monitor_name(connector: Option<&str>, index: usize, used: &mut HashSet<String>) -> String {
    let base = connector
        .filter(|connector| !connector.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("monitor-{index}"));
    let mut name = base.clone();
    let mut suffix = 2;
    while !used.insert(name.clone()) {
        name = format!("{base}#{suffix}");
        suffix += 1;
    }
    name
}

fn monitor_list(display: &gdk::Display) -> Vec<gdk::Monitor> {
    let model = display.monitors();
    (0..model.n_items())
        .filter_map(|index| model.item(index))
        .filter_map(|object| object.downcast::<gdk::Monitor>().ok())
        .collect()
}

fn selected_monitors(all: &[gdk::Monitor], setting: &Monitors) -> Vec<gdk::Monitor> {
    match setting {
        Monitors::Primary => {
            let selected: Vec<gdk::Monitor> = all.iter().take(1).cloned().collect();
            if let Some(monitor) = selected.first() {
                eprintln!(
                    "hypr-desk: monitors=\"primary\" uses the first GDK monitor ({})",
                    monitor
                        .connector()
                        .map(|connector| connector.to_string())
                        .unwrap_or_else(|| "no connector".to_string())
                );
            }
            selected
        }
        Monitors::All => all.to_vec(),
        Monitors::List(names) => {
            let selected: Vec<gdk::Monitor> = all
                .iter()
                .filter(|monitor| {
                    monitor
                        .connector()
                        .map(|connector| names.iter().any(|name| name == connector.as_str()))
                        .unwrap_or(false)
                })
                .cloned()
                .collect();
            if selected.is_empty() {
                eprintln!(
                    "hypr-desk: no configured monitor matched {names:?}; falling back to the first monitor"
                );
                all.iter().take(1).cloned().collect()
            } else {
                selected
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::monitor_name;
    use std::collections::HashSet;

    #[test]
    fn disambiguates_duplicate_and_missing_connectors() {
        let mut used = HashSet::new();
        assert_eq!(monitor_name(Some("eDP-1"), 0, &mut used), "eDP-1");
        assert_eq!(monitor_name(Some("eDP-1"), 1, &mut used), "eDP-1#2");
        assert_eq!(monitor_name(None, 2, &mut used), "monitor-2");
        assert_eq!(monitor_name(Some(""), 3, &mut used), "monitor-3");
    }
}
