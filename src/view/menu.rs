use std::rc::Rc;

use gtk::prelude::*;
use gtk::{Align, gdk, gio, glib, pango};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use super::{DesktopView, format_size, format_time, property_row};
use crate::persist::{CleanupAlignment, SortDirection, SortMode};

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuPage {
    Sort,
    SortDirection,
    IconSize,
    CleanupDirection,
    Properties,
    OpenWith,
}

impl DesktopView {
    pub(super) fn show_empty_menu(self: &Rc<Self>, x: f64, y: f64) {
        self.menu_anchor.set((x, y));
        self.build_empty_menu();
    }

    fn build_empty_menu(self: &Rc<Self>) {
        self.open_panel(220);
        self.menu_button("New Folder", false, |view| {
            view.show_menu_wait("Creating New Folder…");
            view.activate("view.new-folder", None);
        });
        self.menu_button("New Text File", false, |view| {
            view.show_menu_wait("Creating New Text File…");
            view.activate("view.new-text-file", None);
        });
        if self.clipboard.borrow().is_some() {
            self.menu_action_button("Paste", "view.paste");
        }
        self.menu_separator();
        self.menu_submenu_button("Sort By", MenuPage::Sort);
        self.menu_submenu_button("Sort Direction", MenuPage::SortDirection);
        self.menu_action_button("Clean Up", "view.clean-up");
        self.menu_submenu_button("Clean Up Direction", MenuPage::CleanupDirection);
        self.menu_submenu_button("Icon Size", MenuPage::IconSize);
        self.menu_separator();
        let hidden = self.settings.borrow().show_hidden;
        self.menu_action_button(
            if hidden {
                "Hide Hidden Files"
            } else {
                "Show Hidden Files"
            },
            "app.toggle-hidden",
        );
        let hide_labels = self.settings.borrow().hide_labels;
        self.menu_choice_button("Hide Labels", hide_labels, |view| {
            view.toggle_labels();
        });
        self.menu_action_button("Open Desktop Folder", "view.open-desktop");
        self.place_panel();
    }

    fn open_submenu(self: &Rc<Self>, page: MenuPage) {
        let Some(submenu) = self.menu_submenu.borrow().clone() else {
            return;
        };
        while let Some(child) = submenu.first_child() {
            submenu.remove(&child);
        }
        let submenu_width = if page == MenuPage::Properties {
            300
        } else {
            220
        };
        submenu.set_size_request(submenu_width, -1);

        match page {
            MenuPage::Sort => {
                self.menu_heading_in(&submenu, "Sort By");
                let current = self.settings.borrow().sort;
                for (sort, label, action) in [
                    (SortMode::Name, "Name", "view.sort-name"),
                    (SortMode::Kind, "Kind", "view.sort-kind"),
                    (SortMode::Modified, "Date Modified", "view.sort-modified"),
                    (SortMode::Size, "Size", "view.sort-size"),
                ] {
                    let action = action.to_string();
                    self.menu_choice_button_in(&submenu, label, current == sort, move |view| {
                        view.activate(&action, None);
                    });
                }
            }
            MenuPage::SortDirection => {
                self.menu_heading_in(&submenu, "Sort Direction");
                let current = self.settings.borrow().sort_direction;
                for (direction, label) in [
                    (SortDirection::Auto, "Default"),
                    (SortDirection::Ascending, "Ascending"),
                    (SortDirection::Descending, "Descending"),
                ] {
                    self.menu_choice_button_in(
                        &submenu,
                        label,
                        current == direction,
                        move |view| {
                            view.set_sort_direction(direction);
                        },
                    );
                }
            }
            MenuPage::CleanupDirection => {
                self.menu_heading_in(&submenu, "Clean Up Direction");
                let current = self.settings.borrow().cleanup_alignment;
                for (alignment, label) in [
                    (CleanupAlignment::Top, "Top"),
                    (CleanupAlignment::Bottom, "Bottom"),
                    (CleanupAlignment::Left, "Left"),
                    (CleanupAlignment::Right, "Right"),
                ] {
                    self.menu_choice_button_in(
                        &submenu,
                        label,
                        current == alignment,
                        move |view| {
                            view.set_cleanup_alignment(alignment);
                        },
                    );
                }
            }
            MenuPage::IconSize => {
                self.menu_heading_in(&submenu, "Icon Size");
                let current = self.settings.borrow().icon_size;
                for size in [32, 48, 64, 96, 128, 160] {
                    let target = size.to_variant();
                    self.menu_choice_button_in(
                        &submenu,
                        &size.to_string(),
                        current == size,
                        move |view| {
                            view.activate("app.set-size", Some(&target));
                        },
                    );
                }
            }
            MenuPage::Properties => {
                self.menu_heading_in(&submenu, "Properties");
                self.append_properties(&submenu);
            }
            MenuPage::OpenWith => self.build_open_with_submenu(&submenu),
        }

        submenu.set_visible(true);
        self.place_panel();
    }

    pub(super) fn show_item_menu(self: &Rc<Self>, x: f64, y: f64) {
        self.menu_anchor.set((x, y));
        self.open_panel(220);
        self.menu_action_button("Open", "view.open");
        self.menu_action_button("Quick Look", "view.preview");
        self.menu_submenu_button("Open With…", MenuPage::OpenWith);
        self.menu_button("Rename", true, |view| view.rename_selected());
        self.menu_action_button("Move to Trash", "view.trash");
        self.menu_separator();
        self.menu_action_button("Copy", "view.copy");
        self.menu_action_button("Cut", "view.cut");
        self.menu_separator();
        self.menu_submenu_button("Properties", MenuPage::Properties);
        self.place_panel();
    }

    pub(super) fn panel(&self) -> gtk::Box {
        self.menu_panel
            .borrow()
            .as_ref()
            .cloned()
            .expect("menu panel missing")
    }

    pub(super) fn close_submenu(&self) {
        if let Some(submenu) = self.menu_submenu.borrow().as_ref() {
            submenu.set_visible(false);
            while let Some(child) = submenu.first_child() {
                submenu.remove(&child);
            }
        }
    }

    pub(super) fn open_panel(self: &Rc<Self>, width: i32) {
        self.clear_hover();
        self.close_submenu();
        self.menu_open.set(true);
        let panel = if let Some(panel) = self.menu_panel.borrow().clone() {
            panel
        } else {
            let window = gtk::Window::new();
            window.add_css_class("desk-menu-window");
            window.set_decorated(false);
            window.set_default_size(400, 400);
            window.init_layer_shell();
            window.set_layer(Layer::Overlay);
            window.set_namespace(Some("hypr-desk-menu"));
            window.set_monitor(Some(&self.monitor));
            window.set_keyboard_mode(KeyboardMode::OnDemand);
            window.set_exclusive_zone(0);
            for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
                window.set_anchor(edge, true);
            }

            let scrim = gtk::DrawingArea::new();
            scrim.add_css_class("desk-menu-scrim");
            scrim.set_hexpand(true);
            scrim.set_vexpand(true);

            let panel = gtk::Box::new(gtk::Orientation::Vertical, 2);
            panel.add_css_class("desk-menu");
            panel.set_halign(Align::Start);
            panel.set_valign(Align::Start);

            let submenu = gtk::Box::new(gtk::Orientation::Vertical, 2);
            submenu.add_css_class("desk-menu");
            submenu.set_halign(Align::Start);
            submenu.set_valign(Align::Start);
            submenu.set_size_request(220, -1);
            submenu.set_visible(false);

            let overlay = gtk::Overlay::new();
            overlay.set_child(Some(&scrim));
            overlay.add_overlay(&panel);
            overlay.add_overlay(&submenu);
            window.set_child(Some(&overlay));

            let weak = Rc::downgrade(self);
            let dismiss = gtk::GestureClick::new();
            dismiss.set_button(gdk::BUTTON_PRIMARY);
            dismiss.connect_pressed(move |_, _, _, _| {
                if let Some(view) = weak.upgrade() {
                    view.close_panel();
                }
            });
            scrim.add_controller(dismiss);

            let weak = Rc::downgrade(self);
            let reposition = gtk::GestureClick::new();
            reposition.set_button(gdk::BUTTON_SECONDARY);
            reposition.connect_pressed(move |_, _, x, y| {
                if let Some(view) = weak.upgrade() {
                    view.show_secondary_menu(x, y);
                }
            });
            scrim.add_controller(reposition);

            let weak = Rc::downgrade(self);
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            keys.connect_key_pressed(move |_, key, _, _| {
                if key == gdk::Key::Escape {
                    if let Some(view) = weak.upgrade() {
                        view.close_panel();
                    }
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            window.add_controller(keys);

            let weak = Rc::downgrade(self);
            let motion = gtk::EventControllerMotion::new();
            motion.connect_motion(move |_, x, y| {
                if let Some(view) = weak.upgrade() {
                    view.pointer.set((x, y));
                }
            });
            window.add_controller(motion);

            window.present();
            *self.menu_window.borrow_mut() = Some(window);
            *self.menu_panel.borrow_mut() = Some(panel.clone());
            *self.menu_submenu.borrow_mut() = Some(submenu);
            panel
        };

        while let Some(child) = panel.first_child() {
            panel.remove(&child);
        }
        panel.set_size_request(width, -1);
    }

    pub(super) fn place_panel(&self) {
        let panel = self.panel();
        let (x, y) = self.menu_anchor.get();
        let (screen_width, screen_height) = self.size.get();
        panel.set_margin_start(0);
        panel.set_margin_top(0);
        let (_, natural_width, _, _) = panel.measure(gtk::Orientation::Horizontal, -1);
        let (_, natural_height, _, _) = panel.measure(gtk::Orientation::Vertical, natural_width);
        let x = (x.round() as i32).max(8);
        let y = (y.round() as i32).max(8);
        let x = if x + natural_width + 8 <= screen_width {
            x
        } else {
            (x - natural_width).max(8)
        };
        let y = if y + natural_height + 8 <= screen_height {
            y
        } else {
            (y - natural_height).max(8)
        };
        panel.set_margin_start(x);
        panel.set_margin_top(y);

        let Some(submenu) = self.menu_submenu.borrow().clone() else {
            return;
        };
        if !submenu.is_visible() {
            return;
        }
        submenu.set_margin_start(0);
        submenu.set_margin_top(0);
        let (_, submenu_width, _, _) = submenu.measure(gtk::Orientation::Horizontal, -1);
        let (_, submenu_height, _, _) = submenu.measure(gtk::Orientation::Vertical, submenu_width);
        let gap = 2;
        let submenu_x = if x + natural_width + gap + submenu_width + 8 <= screen_width {
            x + natural_width + gap
        } else {
            (x - submenu_width - gap).max(8)
        };
        let submenu_y = y.min((screen_height - submenu_height - 8).max(8));
        submenu.set_margin_start(submenu_x);
        submenu.set_margin_top(submenu_y);
    }

    pub(super) fn close_panel(self: &Rc<Self>) {
        if !self.menu_open.replace(false) {
            return;
        }
        let window = self.menu_window.borrow_mut().take();
        self.menu_panel.borrow_mut().take();
        self.menu_submenu.borrow_mut().take();
        let weak = Rc::downgrade(self);
        if let Some(window) = window {
            window.set_visible(false);
            glib::idle_add_local_once(move || {
                window.destroy();
                if let Some(view) = weak.upgrade()
                    && !view.panel_open()
                    && view.editing.borrow().is_none()
                    && view.preview_current.borrow().is_none()
                {
                    view.focus_desktop();
                }
            });
        } else {
            self.focus_desktop();
        }
        self.root.grab_focus();
        self.flush_deferred_relayout();
    }

    pub(super) fn focus_desktop(&self) {
        let Some(window) = self.root.root().and_downcast::<gtk::Window>() else {
            return;
        };
        window.present();
        if let Some(surface) = window.surface()
            && let Some(toplevel) = surface.downcast_ref::<gdk::Toplevel>()
        {
            toplevel.focus(gdk::CURRENT_TIME);
        }
    }

    pub(super) fn panel_open(&self) -> bool {
        self.menu_open.get()
    }

    fn activate(&self, action: &str, target: Option<&glib::Variant>) {
        if let Err(err) = self.root.activate_action(action, target) {
            eprintln!("hypr-desk: cannot activate {action}: {err}");
        }
    }

    pub(super) fn menu_button(
        self: &Rc<Self>,
        label: &str,
        close: bool,
        invoke: impl Fn(&Rc<Self>) + 'static,
    ) {
        let text = gtk::Label::new(Some(label));
        text.set_xalign(0.0);
        text.set_hexpand(true);
        let button = gtk::Button::new();
        button.add_css_class("desk-menu-item");
        button.set_halign(Align::Fill);
        button.set_child(Some(&text));
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                if close {
                    view.close_panel();
                }
                invoke(&view);
            }
        });
        self.panel().append(&button);
    }

    fn menu_action_button(self: &Rc<Self>, label: &str, action: &str) {
        let action = action.to_string();
        self.menu_button(label, true, move |view| {
            view.activate(&action, None);
        });
    }

    fn menu_choice_button(
        self: &Rc<Self>,
        label: &str,
        checked: bool,
        invoke: impl Fn(&Rc<Self>) + 'static,
    ) {
        let panel = self.panel();
        self.menu_choice_button_in(&panel, label, checked, invoke);
    }

    fn menu_choice_button_in(
        self: &Rc<Self>,
        container: &gtk::Box,
        label: &str,
        checked: bool,
        invoke: impl Fn(&Rc<Self>) + 'static,
    ) {
        let check = gtk::Label::new(Some(if checked { "✓" } else { " " }));
        check.add_css_class("desk-menu-check");
        check.set_size_request(18, -1);
        check.set_xalign(0.5);
        check.set_hexpand(false);

        let text = gtk::Label::new(Some(label));
        text.set_xalign(0.0);
        text.set_hexpand(true);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.set_halign(Align::Fill);
        row.set_valign(Align::Center);
        row.set_hexpand(true);
        row.append(&text);
        row.append(&check);

        let button = gtk::Button::new();
        button.add_css_class("desk-menu-item");
        button.set_halign(Align::Fill);
        button.set_child(Some(&row));

        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.close_panel();
                invoke(&view);
            }
        });
        container.append(&button);
    }

    fn menu_submenu_button(self: &Rc<Self>, label: &str, page: MenuPage) {
        let text = gtk::Label::new(Some(label));
        text.set_xalign(0.0);
        text.set_hexpand(true);
        let arrow = gtk::Label::new(Some("›"));
        arrow.add_css_class("desk-menu-arrow");
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        row.append(&text);
        row.append(&arrow);
        let button = gtk::Button::new();
        button.add_css_class("desk-menu-item");
        button.set_halign(Align::Fill);
        button.set_child(Some(&row));
        let weak = Rc::downgrade(self);
        button.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.open_submenu(page);
            }
        });
        self.panel().append(&button);
    }

    pub(super) fn menu_heading(&self, text: &str) {
        let panel = self.panel();
        self.menu_heading_in(&panel, text);
    }

    fn menu_heading_in(&self, container: &gtk::Box, text: &str) {
        let label = gtk::Label::new(Some(text));
        label.add_css_class("desk-menu-heading");
        label.set_xalign(0.0);
        container.append(&label);
    }

    pub(super) fn menu_separator(&self) {
        let separator = gtk::Separator::new(gtk::Orientation::Horizontal);
        separator.add_css_class("desk-menu-separator");
        self.panel().append(&separator);
    }

    fn build_open_with_submenu(self: &Rc<Self>, submenu: &gtk::Box) {
        self.menu_heading_in(submenu, "Open With…");

        let items = self.selected_items();
        let Some(first) = items.first() else {
            return;
        };
        let content_type = if first.is_dir {
            "inode/directory"
        } else {
            first.content_type.as_str()
        };
        let mut apps = gio::AppInfo::all_for_type(content_type);
        apps.retain(|app| app.should_show() && (app.supports_uris() || app.supports_files()));
        apps.sort_by_key(|app| app.display_name().to_lowercase().to_string());

        let files: Vec<gio::File> = items.iter().map(|item| item.file.clone()).collect();
        let uris: Vec<String> = files.iter().map(|file| file.uri().to_string()).collect();

        let app_count = apps.len();
        let list = gtk::ListBox::new();
        list.add_css_class("desk-open-with");
        list.set_selection_mode(gtk::SelectionMode::None);
        list.set_valign(Align::Start);
        if apps.is_empty() {
            let label = gtk::Label::new(Some("No applications found"));
            label.set_margin_top(12);
            label.set_margin_bottom(12);
            list.append(&label);
        }
        for app in apps {
            let image = match app.icon() {
                Some(icon) => gtk::Image::from_gicon(&icon),
                None => gtk::Image::from_icon_name("application-x-executable"),
            };
            image.set_pixel_size(24);
            let label = gtk::Label::new(Some(app.display_name().as_str()));
            label.set_xalign(0.0);
            label.set_hexpand(true);
            label.set_max_width_chars(40);
            label.set_ellipsize(pango::EllipsizeMode::End);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.append(&image);
            row.append(&label);
            let button = gtk::Button::new();
            button.set_child(Some(&row));
            button.add_css_class("desk-menu-item");
            button.set_halign(Align::Fill);

            let files = files.clone();
            let uris = uris.clone();
            let supports_uris = app.supports_uris();
            let weak = Rc::downgrade(self);
            button.connect_clicked(move |_| {
                let result = if supports_uris {
                    app.launch_uris(
                        &uris.iter().map(String::as_str).collect::<Vec<_>>(),
                        None::<&gio::AppLaunchContext>,
                    )
                } else {
                    app.launch(&files, None::<&gio::AppLaunchContext>)
                };
                if let Some(view) = weak.upgrade() {
                    view.close_panel();
                    if let Err(err) = result {
                        view.show_error("Open With failed", &err.to_string());
                    }
                }
            });
            list.append(&button);
        }

        if app_count > 8 {
            let scrolled = gtk::ScrolledWindow::new();
            scrolled.set_child(Some(&list));
            scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
            scrolled.set_propagate_natural_width(true);
            scrolled.set_propagate_natural_height(true);
            scrolled.set_max_content_height(420);
            submenu.append(&scrolled);
        } else {
            submenu.append(&list);
        }
    }

    fn append_properties(&self, container: &gtk::Box) {
        let items = self.selected_items();
        if items.is_empty() {
            return;
        }
        let first = &items[0];
        let name = if items.len() == 1 {
            first.filename.clone()
        } else {
            format!("{} items", items.len())
        };
        let total_size: i64 = items.iter().map(|item| item.size).sum();
        let modified = items.iter().map(|item| item.modified).max().unwrap_or(0);
        let kind = if items.len() > 1 {
            "Multiple items".to_string()
        } else if first.is_dir {
            "Folder".to_string()
        } else {
            gio::content_type_get_description(&first.content_type).to_string()
        };

        property_row(container, "Name", &name);
        property_row(container, "Type", &kind);
        property_row(container, "Size", &format_size(total_size));
        property_row(container, "Modified", &format_time(modified));
    }

    pub(super) fn show_properties(self: &Rc<Self>, x: f64, y: f64) {
        if self.selected_items().is_empty() {
            return;
        }
        self.menu_anchor.set((x, y));
        self.open_panel(300);
        self.menu_heading("Properties");
        self.append_properties(&self.panel());
        self.place_panel();
    }

    pub(crate) fn show_error(self: &Rc<Self>, title: &str, body: &str) {
        let (x, y) = self.pointer.get();
        self.show_message(title, body, x, y);
    }

    pub(super) fn show_message(self: &Rc<Self>, title: &str, body: &str, x: f64, y: f64) {
        self.menu_anchor.set((x, y));
        self.open_panel(300);
        self.menu_heading(title);
        let body_label = gtk::Label::new(Some(body));
        body_label.set_wrap(true);
        body_label.set_xalign(0.0);
        body_label.set_max_width_chars(48);
        self.panel().append(&body_label);
        self.place_panel();
    }
}
