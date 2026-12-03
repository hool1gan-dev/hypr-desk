use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::{Align, gdk, gio, glib, pango};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use crate::model::{DesktopItem, DesktopModel};
use crate::persist::{Persistence, Settings, SortMode};
use crate::state::AppState;
use crate::thumbnails::{ThumbCallback, ThumbJob, ThumbKey, ThumbnailService};
use crate::transfer::{self, Source, TransferEvent, TransferManager, path_exists};
use crate::trust::TrustStore;

const SLOT_RESERVATION: Duration = Duration::from_secs(30);
const PENDING_EDIT_LIFETIME: Duration = Duration::from_secs(5);
const THUMB_RETRY_DELAY: Duration = Duration::from_millis(1200);
const THUMB_RETRY_LIMIT: u8 = 4;
const FOLDER_HOVER_DELAY: Duration = Duration::from_millis(650);
const FOLDER_PULSE_INTERVAL: Duration = Duration::from_millis(140);
const FOLDER_PULSE_TICKS: u8 = 6;

pub struct DesktopView {
    pub root: gtk::Overlay,
    fixed: gtk::Fixed,
    canvas: gtk::DrawingArea,
    rubber: gtk::DrawingArea,
    model: Rc<DesktopModel>,
    settings: Rc<RefCell<Settings>>,
    persistence: Rc<Persistence>,
    transfers: Rc<TransferManager>,
    trust: Rc<TrustStore>,
    thumbnails: Rc<ThumbnailService>,
    thumb_retry_source: RefCell<Option<glib::SourceId>>,
    thumb_retry_attempts: Cell<u8>,
    host: Weak<AppState>,
    monitor_name: String,
    size: Cell<(i32, i32)>,
    page: Cell<usize>,
    page_label: gtk::Label,
    geometry: RefCell<Option<GridGeometry>>,
    assignments: RefCell<HashMap<String, (usize, usize)>>,
    cell_map: RefCell<HashMap<(usize, usize), String>>,
    order: RefCell<Vec<String>>,
    widgets: RefCell<HashMap<String, ItemWidget>>,
    selection: RefCell<Vec<String>>,
    anchor: RefCell<Option<String>>,
    press: RefCell<Option<String>>,
    pending_collapse: RefCell<Option<String>>,
    manual_press: RefCell<Option<(f64, f64)>>,
    band: RefCell<Option<BandRect>>,
    editing: RefCell<Option<Editing>>,
    overlay_edit: RefCell<Option<OverlayEdit>>,
    pending_overlay_edit: Cell<bool>,
    clipboard: RefCell<Option<Clipboard>>,
    tooltip: gtk::Label,
    hovered: RefCell<Option<String>>,
    tooltip_source: RefCell<Option<glib::SourceId>>,
    this: RefCell<Weak<Self>>,
    reserved_slots: RefCell<HashMap<String, Instant>>,
    reservation_source: RefCell<Option<glib::SourceId>>,
    drag_source_item: RefCell<Option<String>>,
    folder_hover: RefCell<Option<String>>,
    folder_hover_source: RefCell<Option<glib::SourceId>>,
    folder_armed: RefCell<Option<String>>,
    folder_pulse_source: RefCell<Option<glib::SourceId>>,
    toast: gtk::Box,
    toast_label: gtk::Label,
    toast_progress: gtk::ProgressBar,
    toast_cancel: gtk::Button,
    active_transfers: RefCell<HashMap<u64, ActiveTransfer>>,
    cut_transfers: RefCell<HashSet<u64>>,
    toast_window: RefCell<Option<gtk::Window>>,
    monitor: gdk::Monitor,
    menu_window: RefCell<Option<gtk::Window>>,
    menu_panel: RefCell<Option<gtk::Box>>,
    menu_open: Cell<bool>,
    menu_anchor: Cell<(f64, f64)>,
    pointer: Cell<(f64, f64)>,
    pending_edit: RefCell<Option<(String, Instant)>>,
    deferred_relayout: Cell<bool>,
    model_listener: Cell<u64>,
}

#[derive(Clone)]
struct ItemWidget {
    root: gtk::Box,
    image: gtk::Image,
    label: gtk::Label,
    fingerprint: String,
    is_image: bool,
    thumbnail_applied: Cell<bool>,
}

struct Editing {
    filename: String,
    container: gtk::Box,
    label: gtk::Label,
    entry: gtk::Entry,
    edit_box: gtk::Box,
    error: gtk::Label,
}

struct OverlayEdit {
    filename: String,
    entry: gtk::Entry,
    error: gtk::Label,
    select: (i32, i32),
    initial_focus: Cell<bool>,
}

#[derive(Clone, Copy)]
struct BandRect {
    x0: f64,
    y0: f64,
    x1: f64,
    y1: f64,
}

#[derive(Clone)]
struct Clipboard {
    cut: bool,
    paths: Vec<PathBuf>,
}

struct ActiveTransfer {
    total_items: usize,
    completed_items: usize,
    bytes: u64,
    total_bytes: u64,
    has_directory: bool,
    verb: &'static str,
}

#[derive(Clone, Copy)]
struct GridGeometry {
    cell_w: i32,
    cell_h: i32,
    columns: usize,
    rows: usize,
    icon_size: i32,
    label_height: i32,
    font_size: i32,
    padding: i32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuPage {
    Empty,
    Sort,
    IconSize,
}

impl Drop for DesktopView {
    fn drop(&mut self) {
        self.teardown();
    }
}

impl DesktopView {
    #[allow(clippy::too_many_arguments)]
    pub fn create(
        model: Rc<DesktopModel>,
        settings: Rc<RefCell<Settings>>,
        persistence: Rc<Persistence>,
        transfers: Rc<TransferManager>,
        trust: Rc<TrustStore>,
        thumbnails: Rc<ThumbnailService>,
        host: Weak<AppState>,
        monitor_name: String,
        monitor: gdk::Monitor,
    ) -> Rc<Self> {
        let canvas = gtk::DrawingArea::new();
        canvas.set_hexpand(true);
        canvas.set_vexpand(true);

        let fixed = gtk::Fixed::new();
        fixed.set_hexpand(true);
        fixed.set_vexpand(true);
        fixed.set_halign(Align::Fill);
        fixed.set_valign(Align::Fill);

        let rubber = gtk::DrawingArea::new();
        rubber.set_hexpand(true);
        rubber.set_vexpand(true);
        rubber.set_can_target(false);

        let toast_label = gtk::Label::new(None);
        toast_label.set_xalign(0.0);
        let toast_progress = gtk::ProgressBar::new();
        toast_progress.set_show_text(false);
        toast_progress.set_size_request(220, -1);
        let toast_cancel = gtk::Button::with_label("Cancel");
        toast_cancel.add_css_class("desk-toast-cancel");
        toast_cancel.set_visible(false);
        let toast = gtk::Box::new(gtk::Orientation::Vertical, 5);
        toast.add_css_class("desk-toast");
        toast.set_halign(Align::Center);
        toast.set_valign(Align::End);
        toast.set_margin_bottom(24);
        toast.set_margin_start(24);
        toast.set_margin_end(24);
        toast.set_can_target(false);
        toast.set_visible(false);
        toast.append(&toast_label);
        toast.append(&toast_progress);
        toast.append(&toast_cancel);

        let page_label = gtk::Label::new(None);
        page_label.add_css_class("desk-page-indicator");
        page_label.set_halign(Align::End);
        page_label.set_valign(Align::End);
        page_label.set_margin_end(16);
        page_label.set_margin_bottom(12);
        page_label.set_can_target(false);
        page_label.set_visible(false);

        let tooltip = gtk::Label::new(None);
        tooltip.add_css_class("desk-tooltip");
        tooltip.set_wrap(true);
        tooltip.set_wrap_mode(pango::WrapMode::WordChar);
        tooltip.set_xalign(0.0);
        tooltip.set_max_width_chars(36);
        tooltip.set_can_target(false);
        tooltip.set_visible(false);
        tooltip.set_halign(Align::Start);
        tooltip.set_valign(Align::Start);

        let root = gtk::Overlay::new();
        root.set_child(Some(&canvas));
        root.add_overlay(&fixed);
        root.add_overlay(&rubber);
        root.add_overlay(&tooltip);
        root.add_overlay(&page_label);
        root.set_focusable(true);

        let view = Rc::new(Self {
            root,
            fixed,
            canvas,
            rubber,
            model,
            settings,
            persistence,
            transfers,
            trust,
            thumbnails,
            thumb_retry_source: RefCell::new(None),
            thumb_retry_attempts: Cell::new(0),
            host,
            monitor_name,
            monitor,
            size: Cell::new((0, 0)),
            page: Cell::new(0),
            page_label,
            geometry: RefCell::new(None),
            assignments: RefCell::new(HashMap::new()),
            cell_map: RefCell::new(HashMap::new()),
            order: RefCell::new(Vec::new()),
            widgets: RefCell::new(HashMap::new()),
            selection: RefCell::new(Vec::new()),
            anchor: RefCell::new(None),
            press: RefCell::new(None),
            pending_collapse: RefCell::new(None),
            manual_press: RefCell::new(None),
            band: RefCell::new(None),
            editing: RefCell::new(None),
            overlay_edit: RefCell::new(None),
            pending_overlay_edit: Cell::new(false),
            clipboard: RefCell::new(None),
            tooltip,
            hovered: RefCell::new(None),
            tooltip_source: RefCell::new(None),
            this: RefCell::new(Weak::new()),
            reserved_slots: RefCell::new(HashMap::new()),
            reservation_source: RefCell::new(None),
            drag_source_item: RefCell::new(None),
            folder_hover: RefCell::new(None),
            folder_hover_source: RefCell::new(None),
            folder_armed: RefCell::new(None),
            folder_pulse_source: RefCell::new(None),
            toast,
            toast_label,
            toast_progress,
            toast_cancel,
            active_transfers: RefCell::new(HashMap::new()),
            cut_transfers: RefCell::new(HashSet::new()),
            toast_window: RefCell::new(None),
            menu_window: RefCell::new(None),
            menu_panel: RefCell::new(None),
            menu_open: Cell::new(false),
            menu_anchor: Cell::new((0.0, 0.0)),
            pointer: Cell::new((100.0, 100.0)),
            pending_edit: RefCell::new(None),
            deferred_relayout: Cell::new(false),
            model_listener: Cell::new(0),
        });

        *view.this.borrow_mut() = Rc::downgrade(&view);
        let weak = Rc::downgrade(&view);
        view.toast_cancel.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.cancel_active_transfers();
            }
        });
        view.install_drop_target();

        let weak = Rc::downgrade(&view);
        view.canvas.connect_resize(move |_, width, height| {
            if let Some(view) = weak.upgrade() {
                view.size.set((width, height));
                view.relayout();
            }
        });

        let weak = Rc::downgrade(&view);
        let listener = view.model.connect_changed(move || {
            if let Some(view) = weak.upgrade() {
                view.thumb_retry_attempts.set(0);
                view.relayout();
                view.process_pending_edit();
            }
        });
        view.model_listener.set(listener);

        let weak = Rc::downgrade(&view);
        view.rubber.set_draw_func(move |_, cr, _, _| {
            if let Some(view) = weak.upgrade() {
                view.draw_band(cr);
            }
        });

        view.install_input();
        view.install_actions();
        view
    }

    pub fn refresh(&self) {
        self.relayout();
    }

    /// Idempotent teardown used by `Drop` and monitor removal.
    pub fn teardown(&self) {
        let id = self.model_listener.get();
        if id != 0 {
            self.model.disconnect_changed(id);
            self.model_listener.set(0);
        }
        for source in [
            &self.tooltip_source,
            &self.folder_hover_source,
            &self.folder_pulse_source,
            &self.reservation_source,
            &self.thumb_retry_source,
        ] {
            if let Some(source) = source.borrow_mut().take() {
                source.remove();
            }
        }
        self.menu_open.set(false);
        if let Some(window) = self.menu_window.borrow_mut().take() {
            window.destroy();
        }
        if let Some(window) = self.toast_window.borrow_mut().take() {
            window.destroy();
        }
    }

    pub fn clean_up(&self) {
        let names: Vec<String> = {
            let settings = self.settings.borrow();
            self.model
                .visible_items(settings.show_hidden, settings.sort)
                .into_iter()
                .map(|item| item.filename)
                .collect()
        };

        {
            let mut settings = self.settings.borrow_mut();
            if let Some(map) = settings.positions.get_mut(&self.monitor_name) {
                for name in &names {
                    map.remove(name);
                }
            }
        }
        self.relayout();

        let positions = {
            let assignments = self.assignments.borrow();
            let mut settings = self.settings.borrow_mut();
            let map = settings
                .positions
                .entry(self.monitor_name.clone())
                .or_default();
            for name in &names {
                if let Some((column, row)) = assignments.get(name) {
                    map.insert(name.clone(), [*column as i32, *row as i32]);
                }
            }
            settings.positions.clone()
        };
        self.persistence.save_layout_debounced(&positions);
        println!("hypr-desk: cleaned up {} items", names.len());
    }

    fn install_input(self: &Rc<Self>) {
        let primary = gtk::GestureClick::new();
        primary.set_button(1);
        let weak = Rc::downgrade(self);
        primary.connect_pressed(move |gesture, n_press, x, y| {
            if let Some(view) = weak.upgrade() {
                view.on_primary_press(n_press, x, y, gesture.current_event_state());
            }
        });
        let weak = Rc::downgrade(self);
        primary.connect_released(move |gesture, _, x, y| {
            if let Some(view) = weak.upgrade() {
                view.on_primary_release(x, y, gesture.current_event_state());
            }
        });
        let weak = Rc::downgrade(self);
        primary.connect_cancel(move |_, _| {
            if let Some(view) = weak.upgrade() {
                view.cancel_gesture();
            }
        });
        self.root.add_controller(primary);

        let secondary = gtk::GestureClick::new();
        secondary.set_button(3);
        let weak = Rc::downgrade(self);
        secondary.connect_pressed(move |_, _, x, y| {
            if let Some(view) = weak.upgrade() {
                view.on_secondary_press(x, y);
            }
        });
        self.root.add_controller(secondary);

        let motion = gtk::EventControllerMotion::new();
        let weak = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            if let Some(view) = weak.upgrade() {
                view.on_hover_motion(x, y);
            }
        });
        let weak = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(view) = weak.upgrade() {
                view.clear_hover();
            }
        });
        self.root.add_controller(motion);

        let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
        let weak = Rc::downgrade(self);
        scroll.connect_scroll(move |_, _dx, dy| {
            let Some(view) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if dy > 0.0 {
                view.change_page(1);
            } else if dy < 0.0 {
                view.change_page(-1);
            }
            glib::Propagation::Stop
        });
        self.root.add_controller(scroll);

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            if let Some(view) = weak.upgrade() {
                view.on_key_pressed(key, modifiers)
            } else {
                glib::Propagation::Proceed
            }
        });
        self.root.add_controller(keys);
    }

    fn on_primary_press(
        self: &Rc<Self>,
        n_press: i32,
        x: f64,
        y: f64,
        modifiers: gdk::ModifierType,
    ) {
        if self.popover_open() {
            return;
        }
        self.clear_hover();
        if self.editing_contains(x, y) {
            return;
        }
        if self.editing.borrow().is_some() {
            self.finish_rename(true);
            if self.editing.borrow().is_some() {
                return;
            }
        }
        self.root.grab_focus();
        self.pointer.set((x, y));

        let filename = self.filename_at(x, y);
        if n_press == 2 {
            if let Some(filename) = filename {
                self.open_by_filenames(&[filename]);
            }
            return;
        }

        self.press.replace(filename.clone());
        *self.manual_press.borrow_mut() = Some((x, y));
        self.pending_collapse.borrow_mut().take();
        if let Some(filename) = filename {
            if modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
                self.toggle_selection(&filename);
                self.anchor.replace(Some(filename));
            } else if modifiers.contains(gdk::ModifierType::SHIFT_MASK) {
                self.select_range_to(&filename);
            } else if self
                .selection
                .borrow()
                .iter()
                .any(|selected| selected == &filename)
            {
                // Keep a multi-selection intact so a drag can carry all of it.
                // It collapses to this item on release only if no drag starts.
                *self.pending_collapse.borrow_mut() = Some(filename);
            } else {
                self.select_only(&filename);
                self.anchor.replace(Some(filename));
            }
        } else if !modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
            self.clear_selection();
            self.anchor.replace(None);
        }
    }

    fn on_secondary_press(self: &Rc<Self>, x: f64, y: f64) {
        if self.popover_open() {
            return;
        }
        self.clear_hover();
        if self.editing_contains(x, y) {
            return;
        }
        if self.editing.borrow().is_some() {
            self.finish_rename(true);
            if self.editing.borrow().is_some() {
                return;
            }
        }
        self.root.grab_focus();
        self.pointer.set((x, y));

        if let Some(filename) = self.filename_at(x, y) {
            if !self.selection.borrow().contains(&filename) {
                self.select_only(&filename);
            }
            self.show_item_menu(x, y);
        } else {
            self.clear_selection();
            self.show_empty_menu(x, y);
        }
    }

    fn on_key_pressed(
        self: &Rc<Self>,
        key: gdk::Key,
        modifiers: gdk::ModifierType,
    ) -> glib::Propagation {
        if self.editing.borrow().is_some() {
            return glib::Propagation::Proceed;
        }
        if key == gdk::Key::Escape && self.panel_open() {
            self.close_panel();
            return glib::Propagation::Stop;
        }
        if self.panel_open() {
            return glib::Propagation::Proceed;
        }

        let control = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
        match key {
            gdk::Key::a if control => {
                self.select_all();
                glib::Propagation::Stop
            }
            gdk::Key::Escape => {
                self.clear_selection();
                self.close_panel();
                glib::Propagation::Stop
            }
            gdk::Key::Return | gdk::Key::KP_Enter => {
                self.open_selection();
                glib::Propagation::Stop
            }
            gdk::Key::F2 => {
                self.rename_selected();
                glib::Propagation::Stop
            }
            gdk::Key::Delete => {
                self.trash_selection();
                glib::Propagation::Stop
            }
            gdk::Key::c if control => {
                self.set_clipboard(false);
                glib::Propagation::Stop
            }
            gdk::Key::x if control => {
                self.set_clipboard(true);
                glib::Propagation::Stop
            }
            gdk::Key::v if control => {
                self.paste();
                glib::Propagation::Stop
            }
            gdk::Key::Up => {
                self.move_selection(0, -1);
                glib::Propagation::Stop
            }
            gdk::Key::Down => {
                self.move_selection(0, 1);
                glib::Propagation::Stop
            }
            gdk::Key::Left => {
                self.move_selection(-1, 0);
                glib::Propagation::Stop
            }
            gdk::Key::Right => {
                self.move_selection(1, 0);
                glib::Propagation::Stop
            }
            gdk::Key::Home => {
                self.select_order_index(0);
                glib::Propagation::Stop
            }
            gdk::Key::End => {
                self.select_order_index(usize::MAX);
                glib::Propagation::Stop
            }
            gdk::Key::Page_Up => {
                self.change_page(-1);
                glib::Propagation::Stop
            }
            gdk::Key::Page_Down => {
                self.change_page(1);
                glib::Propagation::Stop
            }
            _ => glib::Propagation::Proceed,
        }
    }

    fn relayout(&self) {
        let (width, height) = self.size.get();
        if width <= 0 || height <= 0 {
            return;
        }
        if self.editing.borrow().is_some() || self.overlay_edit.borrow().is_some() {
            self.deferred_relayout.set(true);
            return;
        }
        self.clear_hover();
        self.clear_folder_drop();

        let (items, existing, icon_size, label_font_size, grid_padding, stored) = {
            let settings = self.settings.borrow();
            (
                self.model
                    .visible_items(settings.show_hidden, settings.sort),
                self.model.all_filenames(),
                settings.icon_size,
                settings.label_font_size,
                settings.grid_padding,
                settings
                    .positions
                    .get(&self.monitor_name)
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let present: HashSet<String> = existing.into_iter().collect();
        let stored = self.prune_reserved_slots(stored, &present);
        let reserved: HashSet<String> = self.reserved_slots.borrow().keys().cloned().collect();

        self.prune_selection(&items);
        let geometry = GridGeometry::new(width, height, icon_size, label_font_size, grid_padding);
        let (assignments, _fixes) = compute_assignments(&items, &geometry, &stored, &reserved);

        *self.geometry.borrow_mut() = Some(geometry);
        *self.assignments.borrow_mut() = assignments.clone();
        *self.cell_map.borrow_mut() = assignments
            .iter()
            .map(|(filename, cell)| (*cell, filename.clone()))
            .collect();
        // Geometry corrections are display-only. Persisting them would
        // overwrite valid positions after a temporary smaller window or
        // monitor change.

        let mut placed: Vec<(&DesktopItem, (usize, usize))> = items
            .iter()
            .filter_map(|item| assignments.get(&item.filename).map(|cell| (item, *cell)))
            .collect();
        placed.sort_by_key(|(_, cell)| *cell);
        let max_row = placed.iter().map(|(_, cell)| cell.1).max().unwrap_or(0);
        let pages = (max_row / geometry.rows + 1).max(1);
        let page = self.page.get().min(pages - 1);
        self.page.set(page);
        *self.order.borrow_mut() = placed
            .iter()
            .map(|(item, _)| item.filename.clone())
            .collect();

        let selection = self.selection.borrow().clone();
        println!(
            "hypr-desk: relayout {}x{} items={} fixed={}x{} page={}/{}",
            width,
            height,
            items.len(),
            self.fixed.width(),
            self.fixed.height(),
            page + 1,
            pages
        );
        let page_names: HashSet<String> = placed
            .iter()
            .filter(|(_, (_, row))| geometry.page_of(*row) == page)
            .map(|(item, _)| item.filename.clone())
            .collect();
        let stale: Vec<String> = self
            .widgets
            .borrow()
            .keys()
            .filter(|name| !page_names.contains(*name))
            .cloned()
            .collect();
        for name in stale {
            if let Some(widget) = self.widgets.borrow_mut().remove(&name) {
                self.fixed.remove(&widget.root);
            }
        }

        for (item, (column, row)) in placed {
            let Some((x, y)) = geometry.page_position(column, row, page) else {
                continue;
            };
            let fingerprint = item_fingerprint(item, &geometry);
            let existing = self.widgets.borrow().get(&item.filename).cloned();
            let (widget, is_new) = match existing {
                Some(widget) if widget.fingerprint == fingerprint => (widget, false),
                Some(widget) => {
                    self.fixed.remove(&widget.root);
                    (item_widget(item, &geometry), true)
                }
                None => (item_widget(item, &geometry), true),
            };
            if selection.contains(&item.filename) {
                widget.root.add_css_class("selected");
            } else {
                widget.root.remove_css_class("selected");
            }
            if is_new {
                self.fixed.put(&widget.root, x as f64, y as f64);
                self.attach_drag_source(item, &widget.root);
            } else {
                self.fixed.move_(&widget.root, x as f64, y as f64);
            }
            if item.is_image && !widget.thumbnail_applied.get() {
                self.request_thumbnail(item, geometry.icon_size);
            }
            self.widgets
                .borrow_mut()
                .insert(item.filename.clone(), widget);
        }
        self.update_page_indicator();
        self.schedule_thumbnail_retry();
    }

    fn update_page_indicator(&self) {
        let Some(geometry) = *self.geometry.borrow() else {
            return;
        };
        let max_row = self
            .assignments
            .borrow()
            .values()
            .map(|(_, row)| *row)
            .max()
            .unwrap_or(0);
        let pages = (max_row / geometry.rows + 1).max(1);
        let page = self.page.get().min(pages - 1) + 1;
        if pages <= 1 {
            self.page_label.set_visible(false);
            return;
        }
        self.page_label.set_text(&format!("{page} / {pages}"));
        self.page_label.set_visible(true);
    }

    fn change_page(&self, delta: i32) {
        let Some(geometry) = *self.geometry.borrow() else {
            return;
        };
        let max_row = self
            .assignments
            .borrow()
            .values()
            .map(|(_, row)| *row)
            .max()
            .unwrap_or(0);
        let pages = (max_row / geometry.rows + 1).max(1);
        let current = self.page.get();
        let next = if delta < 0 {
            current.saturating_sub(1)
        } else {
            (current + 1).min(pages - 1)
        };
        if next != current {
            self.page.set(next);
            self.relayout();
        }
    }

    fn page_for_row(&self, row: usize) -> usize {
        self.geometry
            .borrow()
            .as_ref()
            .map(|geometry| geometry.page_of(row))
            .unwrap_or(0)
    }

    fn drop_item(&self, filename: &str, column: usize, row: usize) {
        let Some(old_cell) = self.assignments.borrow().get(filename).copied() else {
            return;
        };
        if old_cell == (column, row) {
            return;
        }

        let occupant = self
            .cell_map
            .borrow()
            .get(&(column, row))
            .filter(|name| name.as_str() != filename)
            .cloned();

        {
            let mut assignments = self.assignments.borrow_mut();
            if let Some(occupant) = &occupant {
                assignments.insert(occupant.clone(), old_cell);
            }
            assignments.insert(filename.to_string(), (column, row));
            *self.cell_map.borrow_mut() = assignments
                .iter()
                .map(|(name, cell)| (*cell, name.clone()))
                .collect();
            *self.order.borrow_mut() = ordered_filenames(&assignments);
        }

        let positions = {
            let mut settings = self.settings.borrow_mut();
            let map = settings
                .positions
                .entry(self.monitor_name.clone())
                .or_default();
            map.insert(filename.to_string(), [column as i32, row as i32]);
            if let Some(occupant) = &occupant {
                map.insert(occupant.clone(), [old_cell.0 as i32, old_cell.1 as i32]);
            }
            settings.positions.clone()
        };
        self.persistence.save_layout_debounced(&positions);
        if let Some(occupant) = occupant {
            println!("hypr-desk: swapped {filename} with {occupant}");
        } else {
            println!("hypr-desk: moved {filename} to {column},{row}");
        }
    }

    fn prune_selection(&self, items: &[DesktopItem]) {
        let names: HashSet<&str> = items.iter().map(|item| item.filename.as_str()).collect();
        self.selection
            .borrow_mut()
            .retain(|filename| names.contains(filename.as_str()));
        let valid = self
            .anchor
            .borrow()
            .as_ref()
            .map(|anchor| names.contains(anchor.as_str()))
            .unwrap_or(false);
        if !valid {
            self.anchor.borrow_mut().take();
        }
        self.update_selection_styles();
    }

    fn select_only(&self, filename: &str) {
        *self.selection.borrow_mut() = vec![filename.to_string()];
        self.update_selection_styles();
    }

    fn clear_selection(&self) {
        self.selection.borrow_mut().clear();
        self.anchor.borrow_mut().take();
        self.update_selection_styles();
    }

    fn toggle_selection(&self, filename: &str) {
        let mut selection = self.selection.borrow_mut();
        if let Some(index) = selection.iter().position(|name| name == filename) {
            selection.remove(index);
        } else {
            selection.push(filename.to_string());
        }
        drop(selection);
        self.update_selection_styles();
    }

    fn select_all(&self) {
        *self.selection.borrow_mut() = self.order.borrow().clone();
        self.anchor.borrow_mut().take();
        self.update_selection_styles();
    }

    fn select_order_index(&self, index: usize) {
        let filename = {
            let order = self.order.borrow();
            if order.is_empty() {
                return;
            }
            if index == usize::MAX {
                order.last().cloned()
            } else {
                order.get(index).cloned()
            }
        };
        let Some(filename) = filename else {
            return;
        };
        let page = self
            .assignments
            .borrow()
            .get(&filename)
            .map(|(_, row)| self.page_for_row(*row))
            .unwrap_or(0);
        self.select_only(&filename);
        self.anchor.replace(Some(filename));
        if page != self.page.get() {
            self.page.set(page);
        }
        self.relayout();
    }

    fn select_range_to(&self, filename: &str) {
        let order = self.order.borrow();
        let Some(target) = order.iter().position(|name| name == filename) else {
            return;
        };
        let anchor = self.anchor.borrow().clone();
        let Some(anchor) = anchor.and_then(|anchor| order.iter().position(|name| name == &anchor))
        else {
            drop(order);
            self.select_only(filename);
            self.anchor.replace(Some(filename.to_string()));
            return;
        };
        let (start, end) = if anchor <= target {
            (anchor, target)
        } else {
            (target, anchor)
        };
        *self.selection.borrow_mut() = order[start..=end].to_vec();
        drop(order);
        self.update_selection_styles();
    }

    fn update_selection_styles(&self) {
        let selection = self.selection.borrow();
        for (filename, widget) in self.widgets.borrow().iter() {
            if selection.contains(filename) {
                widget.root.add_css_class("selected");
            } else {
                widget.root.remove_css_class("selected");
            }
        }
    }

    fn move_selection(&self, delta_column: i32, delta_row: i32) {
        if self.order.borrow().is_empty() {
            return;
        }
        let Some(current) = self.selection.borrow().last().cloned() else {
            let first = self.order.borrow().first().cloned();
            if let Some(first) = first {
                self.select_only(&first);
                self.anchor.replace(Some(first));
            }
            return;
        };
        let Some(cell) = self.assignments.borrow().get(&current).copied() else {
            return;
        };
        let Some(geometry) = *self.geometry.borrow() else {
            return;
        };
        let max_row = self
            .assignments
            .borrow()
            .values()
            .map(|(_, row)| *row)
            .max()
            .unwrap_or(0);
        let pages = (max_row / geometry.rows + 1).max(1);
        let max_steps = (geometry.rows * pages + geometry.columns).max(1) as i32 + 2;
        for step in 1..=max_steps {
            let column = cell.0 as i32 + delta_column * step;
            let row = cell.1 as i32 + delta_row * step;
            if column < 0 || row < 0 || column >= geometry.columns as i32 {
                break;
            }
            if let Some(filename) = self.filename_at_cell(column as usize, row as usize) {
                self.select_only(&filename);
                self.anchor.replace(Some(filename.clone()));
                let page = geometry.page_of(row as usize);
                if page != self.page.get() {
                    self.page.set(page);
                    self.relayout();
                }
                return;
            }
        }
    }

    fn filename_at(&self, x: f64, y: f64) -> Option<String> {
        let geometry = (*self.geometry.borrow())?;
        if x < geometry.padding as f64 || y < geometry.padding as f64 {
            return None;
        }
        let column = ((x - geometry.padding as f64) / geometry.cell_w as f64).floor() as usize;
        let row = ((y - geometry.padding as f64) / geometry.cell_h as f64).floor() as usize;
        if row >= geometry.rows {
            return None;
        }
        let row = self.page.get() * geometry.rows + row;
        self.filename_at_cell(column, row)
    }

    fn filename_at_cell(&self, column: usize, row: usize) -> Option<String> {
        self.cell_map.borrow().get(&(column, row)).cloned()
    }

    fn finish_band_selection(&self, modifiers: gdk::ModifierType) {
        let Some(band) = *self.band.borrow() else {
            return;
        };
        let x0 = band.x0.min(band.x1);
        let y0 = band.y0.min(band.y1);
        let x1 = band.x0.max(band.x1);
        let y1 = band.y0.max(band.y1);
        let Some(geometry) = *self.geometry.borrow() else {
            return;
        };
        let assignments = self.assignments.borrow();

        let mut selected = Vec::new();
        for filename in self.order.borrow().iter() {
            let Some((column, row)) = assignments.get(filename).copied() else {
                continue;
            };
            let Some((x, y)) = geometry.page_position(column, row, self.page.get()) else {
                continue;
            };
            let item_x0 = x as f64;
            let item_y0 = y as f64;
            let item_x1 = item_x0 + geometry.cell_w as f64;
            let item_y1 = item_y0 + geometry.cell_h as f64;
            if item_x0 < x1 && item_x1 > x0 && item_y0 < y1 && item_y1 > y0 {
                selected.push(filename.clone());
            }
        }

        if modifiers.contains(gdk::ModifierType::CONTROL_MASK) {
            let mut selection = self.selection.borrow_mut();
            for filename in selected {
                if !selection.contains(&filename) {
                    selection.push(filename);
                }
            }
        } else {
            *self.selection.borrow_mut() = selected;
        }
        self.anchor.borrow_mut().take();
        self.update_selection_styles();
    }

    fn draw_band(&self, cr: &gtk::cairo::Context) {
        let Some(band) = *self.band.borrow() else {
            return;
        };
        let x = band.x0.min(band.x1);
        let y = band.y0.min(band.y1);
        let width = (band.x1 - band.x0).abs();
        let height = (band.y1 - band.y0).abs();
        if width < 1.0 || height < 1.0 {
            return;
        }
        cr.set_source_rgba(0.35, 0.55, 1.0, 0.22);
        cr.rectangle(x, y, width, height);
        let _ = cr.fill();
        cr.set_source_rgba(0.55, 0.75, 1.0, 0.85);
        cr.set_line_width(1.0);
        cr.rectangle(x, y, width, height);
        let _ = cr.stroke();
    }

    fn popover_open(&self) -> bool {
        self.panel_open()
    }

    fn prune_reserved_slots(
        &self,
        mut stored: HashMap<String, [i32; 2]>,
        present: &HashSet<String>,
    ) -> HashMap<String, [i32; 2]> {
        let mut expired = Vec::new();
        {
            let mut reserved = self.reserved_slots.borrow_mut();
            reserved.retain(|name, started| {
                if present.contains(name) || !stored.contains_key(name) {
                    return false;
                }
                if started.elapsed() >= SLOT_RESERVATION {
                    expired.push(name.clone());
                    false
                } else {
                    true
                }
            });
            for name in stored.keys() {
                if !present.contains(name) && !reserved.contains_key(name) {
                    reserved.insert(name.clone(), Instant::now());
                }
            }
        }

        if !expired.is_empty() {
            let positions = {
                let mut settings = self.settings.borrow_mut();
                if let Some(map) = settings.positions.get_mut(&self.monitor_name) {
                    for name in &expired {
                        map.remove(name);
                    }
                }
                settings.positions.clone()
            };
            self.persistence.save_layout_debounced(&positions);
            for name in &expired {
                stored.remove(name);
            }
        }

        self.schedule_reservation_timeout();
        stored
    }

    fn schedule_reservation_timeout(&self) {
        if let Some(source) = self.reservation_source.borrow_mut().take() {
            source.remove();
        }
        let wait = self
            .reserved_slots
            .borrow()
            .values()
            .map(|started| {
                SLOT_RESERVATION
                    .checked_sub(started.elapsed())
                    .unwrap_or(Duration::ZERO)
            })
            .min();
        let Some(wait) = wait else {
            return;
        };
        let weak = self.this.borrow().clone();
        let id = glib::timeout_add_local_once(wait.max(Duration::from_millis(10)), move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            *view.reservation_source.borrow_mut() = None;
            view.relayout();
        });
        *self.reservation_source.borrow_mut() = Some(id);
    }

    fn request_thumbnail(&self, item: &DesktopItem, size: i32) {
        let key = ThumbKey {
            filename: item.filename.clone(),
            size,
            modified: item.modified,
            modified_usec: item.modified_usec,
            file_size: item.size,
        };
        let Some(source) = item.file.path() else {
            return;
        };
        let job = ThumbJob {
            key,
            source,
            thumbnail: item.thumbnail_path.clone(),
            thumbnail_valid: item.thumbnail_valid,
        };
        let weak = self.this.borrow().clone();
        let callback: ThumbCallback = Rc::new(move |key, texture| {
            if let Some(view) = weak.upgrade() {
                view.apply_thumbnail(key, texture);
            }
        });
        self.thumbnails.request(job, callback);
    }

    fn apply_thumbnail(&self, key: &ThumbKey, texture: &gdk::Texture) {
        let Some(item) = self.model.item(&key.filename) else {
            return;
        };
        if item.modified != key.modified
            || item.modified_usec != key.modified_usec
            || item.size != key.file_size
        {
            return;
        }
        let current_size = self
            .geometry
            .borrow()
            .as_ref()
            .map(|geometry| geometry.icon_size);
        if current_size != Some(key.size) {
            return;
        }
        let widget = self.widgets.borrow().get(&key.filename).cloned();
        if let Some(widget) = widget {
            widget.thumbnail_applied.set(true);
            widget.image.set_paintable(Some(texture));
            widget.image.set_pixel_size(key.size);
        }
    }

    fn schedule_thumbnail_retry(&self) {
        if self.thumb_retry_source.borrow().is_some()
            || self.thumb_retry_attempts.get() >= THUMB_RETRY_LIMIT
        {
            return;
        }
        let pending = self
            .widgets
            .borrow()
            .values()
            .any(|widget| widget.is_image && !widget.thumbnail_applied.get());
        if !pending {
            return;
        }
        let weak = self.this.borrow().clone();
        let id = glib::timeout_add_local_once(THUMB_RETRY_DELAY, move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            *view.thumb_retry_source.borrow_mut() = None;
            let pending = view
                .widgets
                .borrow()
                .values()
                .any(|widget| widget.is_image && !widget.thumbnail_applied.get());
            if !pending {
                return;
            }
            let attempts = view.thumb_retry_attempts.get().saturating_add(1);
            view.thumb_retry_attempts.set(attempts);
            if attempts <= THUMB_RETRY_LIMIT {
                view.relayout();
            }
        });
        *self.thumb_retry_source.borrow_mut() = Some(id);
    }

    fn install_drop_target(&self) {
        let weak = self.this.borrow().clone();
        let drop = gtk::DropTarget::new(
            gdk::FileList::static_type(),
            gdk::DragAction::COPY | gdk::DragAction::MOVE,
        );
        drop.set_preload(true);
        let weak_enter = weak.clone();
        drop.connect_enter(move |target, x, y| {
            if let Some(view) = weak_enter.upgrade() {
                view.update_folder_hover(x, y);
            }
            drop_action(offered_actions(target))
        });
        let drop_for_motion = drop.clone();
        let weak_motion = weak.clone();
        drop_for_motion.connect_motion(move |target, x, y| {
            if let Some(view) = weak_motion.upgrade() {
                view.update_folder_hover(x, y);
            }
            drop_action(offered_actions(target))
        });
        let weak_leave = weak.clone();
        drop.connect_leave(move |_| {
            if let Some(view) = weak_leave.upgrade() {
                view.clear_folder_drop();
            }
        });
        drop.connect_drop(move |target, value, x, y| {
            let action = drop_action(offered_actions(target));
            let Some(view) = weak.upgrade() else {
                return false;
            };
            let result = view.on_file_drop(value, x, y, action == gdk::DragAction::MOVE);
            view.clear_folder_drop();
            result
        });
        self.fixed.add_controller(drop);

        // A second DropTarget for text/uri-list would compete with the
        // GdkFileList target for internal drags and prevent drops from
        // completing. Internal and GIO drags provide GdkFileList; URI-only
        // external drops remain a documented limitation.
    }

    fn attach_drag_source(&self, item: &DesktopItem, root: &gtk::Box) {
        let weak = self.this.borrow().clone();
        let filename = item.filename.clone();
        let source = gtk::DragSource::new();
        source.set_actions(gdk::DragAction::COPY | gdk::DragAction::MOVE);
        let weak_prepare = weak.clone();
        let prepare_name = filename.clone();
        source.connect_prepare(move |_, _, _| {
            let view = weak_prepare.upgrade()?;
            let provider = view.drag_content_provider(&prepare_name)?;
            *view.drag_source_item.borrow_mut() = Some(prepare_name.clone());
            Some(provider)
        });
        let weak_begin = self.this.borrow().clone();
        let begin_name = item.filename.clone();
        source.connect_drag_begin(move |_, _| {
            if let Some(view) = weak_begin.upgrade() {
                view.clear_hover();
                view.clear_folder_drop();
                *view.drag_source_item.borrow_mut() = Some(begin_name.clone());
                view.pending_collapse.borrow_mut().take();
                view.press.borrow_mut().take();
                view.manual_press.borrow_mut().take();
            }
        });
        source.connect_drag_end(move |_, _, _| {
            if let Some(view) = weak.upgrade() {
                view.clear_folder_drop();
                view.drag_source_item.borrow_mut().take();
                view.pending_collapse.borrow_mut().take();
                view.press.borrow_mut().take();
                view.manual_press.borrow_mut().take();
            }
        });
        root.add_controller(source);
    }

    fn drag_content_provider(&self, filename: &str) -> Option<gdk::ContentProvider> {
        let selected = self.selection.borrow().iter().any(|name| name == filename);
        let items = if selected {
            self.selected_items()
        } else {
            self.model.item(filename).into_iter().collect()
        };
        let files: Vec<gio::File> = items.into_iter().map(|item| item.file).collect();
        if files.is_empty() {
            return None;
        }

        Some(file_content_provider(&files))
    }

    fn internal_drop_names(&self, value: &glib::Value) -> Vec<String> {
        let Ok(file_list) = value.get::<gdk::FileList>() else {
            return Vec::new();
        };
        let mut names = Vec::new();
        for file in file_list.files() {
            let Some(path) = file.path() else {
                return Vec::new();
            };
            if path.parent() != Some(self.model.dir()) {
                return Vec::new();
            }
            let Some(filename) = path.file_name().and_then(|name| name.to_str()) else {
                return Vec::new();
            };
            if self.model.item(filename).is_none() {
                return Vec::new();
            }
            names.push(filename.to_string());
        }
        names
    }

    fn move_selection_to_cell(
        &self,
        grabbed: &str,
        names: &[String],
        column: usize,
        row: usize,
    ) -> bool {
        if names.len() <= 1 {
            self.drop_item(grabbed, column, row);
            self.reposition_items();
            return true;
        }
        let Some(geometry) = *self.geometry.borrow() else {
            return false;
        };
        let assignments = self.assignments.borrow();
        let Some(old) = assignments.get(grabbed).copied() else {
            return false;
        };
        let delta_column = column as i64 - old.0 as i64;
        let delta_row = row as i64 - old.1 as i64;
        let selected: HashSet<&str> = names.iter().map(String::as_str).collect();
        let mut targets = Vec::new();
        for name in names {
            let Some(cell) = assignments.get(name).copied() else {
                return false;
            };
            let target_column = cell.0 as i64 + delta_column;
            let target_row = cell.1 as i64 + delta_row;
            if target_column < 0 || target_row < 0 || target_column >= geometry.columns as i64 {
                return false;
            }
            targets.push((name.clone(), (target_column as usize, target_row as usize)));
        }
        let conflicts = targets.iter().any(|(_, target)| {
            assignments
                .iter()
                .any(|(name, cell)| cell == target && !selected.contains(name.as_str()))
        });
        if conflicts {
            return false;
        }
        drop(assignments);
        let positions = {
            let mut assignments = self.assignments.borrow_mut();
            let mut settings = self.settings.borrow_mut();
            let map = settings
                .positions
                .entry(self.monitor_name.clone())
                .or_default();
            for (name, target) in &targets {
                assignments.insert(name.clone(), *target);
                map.insert(name.clone(), [target.0 as i32, target.1 as i32]);
            }
            *self.cell_map.borrow_mut() = assignments
                .iter()
                .map(|(name, cell)| (*cell, name.clone()))
                .collect();
            *self.order.borrow_mut() = ordered_filenames(&assignments);
            settings.positions.clone()
        };
        self.persistence.save_layout_debounced(&positions);
        self.relayout();
        true
    }

    fn on_file_drop(
        self: &Rc<Self>,
        value: &glib::Value,
        x: f64,
        y: f64,
        move_files: bool,
    ) -> bool {
        let source_item = self.drag_source_item.borrow_mut().take();
        let internal_names = self.internal_drop_names(value);
        if let Some(filename) = source_item {
            if !self.file_list_contains(value, &filename) {
                return self.import_drop_files(value, x, y, move_files);
            }

            let armed = self.folder_armed.borrow().clone();
            if let Some(folder) = armed {
                let over_folder = self.folder_at(x, y).as_deref() == Some(folder.as_str());
                if over_folder
                    && let Some(folder_item) = self.model.item(&folder)
                    && folder_item.is_dir
                    && let Some(path) = folder_item.file.path()
                {
                    let names = if internal_names.is_empty() {
                        vec![filename.clone()]
                    } else {
                        internal_names.clone()
                    };
                    let sources = self.model.items_by_filenames(&names);
                    let files: Vec<gio::File> = sources.into_iter().map(|item| item.file).collect();
                    if !files.is_empty() {
                        self.clear_folder_drop();
                        if std::fs::symlink_metadata(&path)
                            .map(|metadata| metadata.file_type().is_symlink())
                            .unwrap_or(false)
                        {
                            self.show_error(
                                "Drop failed",
                                "Folder links are not supported as drop targets.",
                            );
                            return false;
                        }
                        return self.import_files(files, path, true);
                    }
                }
                self.clear_folder_drop();
            }

            let Some(geometry) = *self.geometry.borrow() else {
                return false;
            };
            if x < geometry.padding as f64 || y < geometry.padding as f64 {
                return false;
            }
            let column = ((x - geometry.padding as f64) / geometry.cell_w as f64).floor() as i64;
            let row = ((y - geometry.padding as f64) / geometry.cell_h as f64).floor() as i64;
            if column < 0
                || row < 0
                || column >= geometry.columns as i64
                || row >= geometry.rows as i64
            {
                return false;
            }
            let row = self.page.get() * geometry.rows + row as usize;
            let mut names = if internal_names.is_empty() {
                vec![filename.clone()]
            } else {
                internal_names
            };
            // The drop anchor must be the item the user grabbed, not whichever
            // selected item happens to appear first in the model.
            if let Some(index) = names.iter().position(|name| name == &filename) {
                names.swap(0, index);
            } else {
                names.insert(0, filename);
            }
            let grabbed = names[0].clone();
            if !self.move_selection_to_cell(&grabbed, &names, column as usize, row) {
                self.show_error(
                    "Move failed",
                    "The selection does not fit at that position.",
                );
                return false;
            }
            return true;
        }

        if !internal_names.is_empty() {
            let grabbed = internal_names[0].clone();
            let Some(geometry) = *self.geometry.borrow() else {
                return false;
            };
            if x < geometry.padding as f64 || y < geometry.padding as f64 {
                return false;
            }
            let column = ((x - geometry.padding as f64) / geometry.cell_w as f64).floor() as i64;
            let row = ((y - geometry.padding as f64) / geometry.cell_h as f64).floor() as i64;
            if column < 0
                || row < 0
                || column >= geometry.columns as i64
                || row >= geometry.rows as i64
            {
                return false;
            }
            let row = self.page.get() * geometry.rows + row as usize;
            return self.move_selection_to_cell(&grabbed, &internal_names, column as usize, row);
        }

        self.import_drop_files(value, x, y, move_files)
    }

    fn import_drop_files(
        self: &Rc<Self>,
        value: &glib::Value,
        x: f64,
        y: f64,
        move_files: bool,
    ) -> bool {
        let Ok(file_list) = value.get::<gdk::FileList>() else {
            return false;
        };
        let files = file_list.files();
        if files.is_empty() {
            return false;
        }
        let destination = self.drop_destination_directory(x, y);
        self.import_files(files, destination, move_files)
    }

    fn file_list_contains(&self, value: &glib::Value, filename: &str) -> bool {
        let Ok(file_list) = value.get::<gdk::FileList>() else {
            return false;
        };
        let Some(item) = self.model.item(filename) else {
            return false;
        };
        file_list.files().iter().any(|file| file.equal(&item.file))
    }

    fn reposition_items(&self) {
        let Some(geometry) = *self.geometry.borrow() else {
            return;
        };
        let assignments = self.assignments.borrow();
        let widgets = self.widgets.borrow();
        let page = self.page.get();
        for (filename, cell) in assignments.iter() {
            if let Some(widget) = widgets.get(filename)
                && let Some((x, y)) = geometry.page_position(cell.0, cell.1, page)
            {
                self.fixed.move_(&widget.root, x as f64, y as f64);
            }
        }
    }

    fn folder_at(&self, x: f64, y: f64) -> Option<String> {
        let filename = self.filename_at(x, y)?;
        self.model
            .item(&filename)
            .filter(|item| item.is_dir)
            .map(|_| filename)
    }

    fn update_folder_hover(self: &Rc<Self>, x: f64, y: f64) {
        self.pointer.set((x, y));
        if self.drag_source_item.borrow().is_none()
            || self.panel_open()
            || self.editing.borrow().is_some()
            || self.overlay_edit.borrow().is_some()
        {
            self.clear_folder_drop();
            return;
        }

        let dragged = self.drag_source_item.borrow().clone();
        let candidate = self
            .folder_at(x, y)
            .filter(|folder| dragged.as_deref() != Some(folder.as_str()));
        if *self.folder_hover.borrow() == candidate {
            return;
        }
        self.clear_folder_drop();
        if let Some(folder) = candidate {
            *self.folder_hover.borrow_mut() = Some(folder.clone());
            self.schedule_folder_hover(folder);
        }
    }

    fn schedule_folder_hover(self: &Rc<Self>, folder: String) {
        if let Some(id) = self.folder_hover_source.borrow_mut().take() {
            id.remove();
        }
        let weak = self.this.borrow().clone();
        let id = glib::timeout_add_local_once(FOLDER_HOVER_DELAY, move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            *view.folder_hover_source.borrow_mut() = None;
            if view.drag_source_item.borrow().is_none() {
                view.clear_folder_drop();
                return;
            }
            if view.folder_hover.borrow().as_deref() != Some(folder.as_str()) {
                view.clear_folder_drop();
                return;
            }
            let (x, y) = view.pointer.get();
            if view.folder_at(x, y).as_deref() != Some(folder.as_str()) {
                view.clear_folder_drop();
                return;
            }
            if view.folder_armed.borrow().as_deref() != Some(folder.as_str()) {
                view.arm_folder_drop(&folder);
            }
        });
        *self.folder_hover_source.borrow_mut() = Some(id);
    }

    fn arm_folder_drop(self: &Rc<Self>, folder: &str) {
        if let Some(widget) = self
            .widgets
            .borrow()
            .get(folder)
            .map(|widget| widget.root.clone())
        {
            widget.add_css_class("folder-drop-armed");
        }
        *self.folder_armed.borrow_mut() = Some(folder.to_string());
        self.start_folder_pulse(folder);
    }

    fn start_folder_pulse(self: &Rc<Self>, folder: &str) {
        if let Some(id) = self.folder_pulse_source.borrow_mut().take() {
            id.remove();
        }
        let weak = self.this.borrow().clone();
        let folder = folder.to_string();
        let on = Rc::new(Cell::new(false));
        let ticks = Rc::new(Cell::new(0_u8));
        let id = glib::timeout_add_local(FOLDER_PULSE_INTERVAL, move || {
            let Some(view) = weak.upgrade() else {
                return glib::ControlFlow::Break;
            };
            if view.folder_armed.borrow().as_deref() != Some(folder.as_str()) {
                return glib::ControlFlow::Break;
            }
            let Some(widget) = view
                .widgets
                .borrow()
                .get(&folder)
                .map(|widget| widget.root.clone())
            else {
                return glib::ControlFlow::Break;
            };
            let next = !on.get();
            on.set(next);
            if next {
                widget.add_css_class("folder-drop-pulse");
            } else {
                widget.remove_css_class("folder-drop-pulse");
            }
            ticks.set(ticks.get() + 1);
            if ticks.get() >= FOLDER_PULSE_TICKS {
                widget.remove_css_class("folder-drop-pulse");
                *view.folder_pulse_source.borrow_mut() = None;
                return glib::ControlFlow::Break;
            }
            glib::ControlFlow::Continue
        });
        *self.folder_pulse_source.borrow_mut() = Some(id);
    }

    fn clear_folder_drop(&self) {
        if let Some(id) = self.folder_hover_source.borrow_mut().take() {
            id.remove();
        }
        if let Some(id) = self.folder_pulse_source.borrow_mut().take() {
            id.remove();
        }
        let names: Vec<String> = [
            self.folder_hover.borrow_mut().take(),
            self.folder_armed.borrow_mut().take(),
        ]
        .into_iter()
        .flatten()
        .collect();
        if names.is_empty() {
            return;
        }
        let widgets = self.widgets.borrow();
        for name in names {
            if let Some(widget) = widgets.get(&name) {
                widget.root.remove_css_class("folder-drop-armed");
                widget.root.remove_css_class("folder-drop-pulse");
            }
        }
    }

    fn drop_destination_directory(&self, x: f64, y: f64) -> PathBuf {
        if let Some(filename) = self.filename_at(x, y)
            && let Some(item) = self.model.item(&filename)
            && item.is_dir
            && let Some(path) = item.file.path()
        {
            return path;
        }
        self.model.dir().to_path_buf()
    }

    fn on_manual_motion(&self, x: f64, y: f64) {
        let Some((start_x, start_y)) = *self.manual_press.borrow() else {
            return;
        };
        if self.press.borrow().is_some() {
            return;
        }
        if self.panel_open()
            || self.editing.borrow().is_some()
            || self.overlay_edit.borrow().is_some()
        {
            return;
        }

        if let Some(band) = self.band.borrow_mut().as_mut() {
            band.x1 = x;
            band.y1 = y;
            self.rubber.queue_draw();
            return;
        }
        if (x - start_x).abs() < 4.0 && (y - start_y).abs() < 4.0 {
            return;
        }
        *self.band.borrow_mut() = Some(BandRect {
            x0: start_x,
            y0: start_y,
            x1: x,
            y1: y,
        });
        self.clear_hover();
        self.rubber.queue_draw();
    }

    fn cancel_gesture(&self) {
        *self.manual_press.borrow_mut() = None;
        self.press.borrow_mut().take();
        self.pending_collapse.borrow_mut().take();
        if self.band.borrow_mut().take().is_some() {
            self.rubber.queue_draw();
        }
    }

    fn on_primary_release(&self, _x: f64, _y: f64, modifiers: gdk::ModifierType) {
        *self.manual_press.borrow_mut() = None;
        self.press.borrow_mut().take();
        if self.band.borrow().is_some() {
            self.finish_band_selection(modifiers);
            *self.band.borrow_mut() = None;
            self.rubber.queue_draw();
            self.pending_collapse.borrow_mut().take();
            return;
        }
        if let Some(filename) = self.pending_collapse.borrow_mut().take() {
            self.select_only(&filename);
            self.anchor.replace(Some(filename));
        }
    }

    fn on_hover_motion(self: &Rc<Self>, x: f64, y: f64) {
        self.on_manual_motion(x, y);
        if self.panel_open()
            || self.editing.borrow().is_some()
            || self.overlay_edit.borrow().is_some()
            || self.manual_press.borrow().is_some()
            || self.band.borrow().is_some()
        {
            self.clear_hover();
            return;
        }

        let filename = self.filename_at(x, y);
        let unchanged = {
            let hovered = self.hovered.borrow();
            hovered.as_deref() == filename.as_deref()
        };
        if unchanged {
            return;
        }

        *self.hovered.borrow_mut() = filename.clone();
        self.hide_tooltip();

        let Some(filename) = filename else {
            return;
        };
        let truncated = self
            .widgets
            .borrow()
            .get(&filename)
            .map(|widget| widget.label.layout().is_ellipsized())
            .unwrap_or(false);
        if !truncated {
            return;
        }

        let weak = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(std::time::Duration::from_millis(500), move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            *view.tooltip_source.borrow_mut() = None;
            if view.hovered.borrow().as_deref() != Some(filename.as_str()) {
                return;
            }
            if view.panel_open()
                || view.editing.borrow().is_some()
                || view.overlay_edit.borrow().is_some()
                || view.manual_press.borrow().is_some()
                || view.band.borrow().is_some()
            {
                return;
            }
            view.show_tooltip(&filename);
        });
        *self.tooltip_source.borrow_mut() = Some(id);
    }

    fn clear_hover(&self) {
        self.hovered.borrow_mut().take();
        self.hide_tooltip();
    }

    fn hide_tooltip(&self) {
        if let Some(source) = self.tooltip_source.borrow_mut().take() {
            source.remove();
        }
        if self.tooltip.is_visible() {
            self.tooltip.set_visible(false);
        }
    }

    fn show_tooltip(&self, filename: &str) {
        let Some(item) = self.model.item(filename) else {
            return;
        };
        let Some(cell) = self.assignments.borrow().get(filename).copied() else {
            return;
        };
        let Some(geometry) = *self.geometry.borrow() else {
            return;
        };
        let (screen_width, screen_height) = self.size.get();

        let max_chars = ((geometry.cell_w - 12) / 8).clamp(12, 32);
        self.tooltip.set_max_width_chars(max_chars);
        self.tooltip.set_text(&item.name);
        self.tooltip.set_margin_start(0);
        self.tooltip.set_margin_top(0);
        self.tooltip.set_visible(true);
        self.tooltip.queue_resize();
        let (_, width, _, _) = self.tooltip.measure(gtk::Orientation::Horizontal, -1);
        let (_, height, _, _) = self.tooltip.measure(gtk::Orientation::Vertical, width);

        let Some((cell_x, cell_y)) = geometry.page_position(cell.0, cell.1, self.page.get()) else {
            return;
        };
        let mut x = cell_x + (geometry.cell_w - width) / 2;
        let mut y = cell_y + geometry.cell_h + 2;
        if y + height > screen_height - 8 {
            y = (cell_y - height - 2).max(8);
        }
        x = x.clamp(8, (screen_width - width - 8).max(8));

        self.tooltip.set_margin_start(x);
        self.tooltip.set_margin_top(y);
        self.tooltip.set_visible(true);
    }

    fn editing_contains(&self, x: f64, y: f64) -> bool {
        let editing = self.editing.borrow();
        let Some(editing) = editing.as_ref() else {
            return false;
        };
        editing
            .entry
            .compute_bounds(&self.root)
            .map(|bounds| {
                x >= bounds.x() as f64
                    && x <= (bounds.x() + bounds.width()) as f64
                    && y >= bounds.y() as f64
                    && y <= (bounds.y() + bounds.height()) as f64
            })
            .unwrap_or(false)
    }

    fn rename_selected(self: &Rc<Self>) {
        let selection = self.selection.borrow().clone();
        if let [filename] = selection.as_slice() {
            self.start_rename(filename);
        }
    }

    fn start_rename(self: &Rc<Self>, filename: &str) {
        if self.editing.borrow().is_some() {
            return;
        }
        let Some(item) = self.model.item(filename) else {
            return;
        };
        let Some((container, label)) = self
            .widgets
            .borrow()
            .get(filename)
            .map(|widget| (widget.root.clone(), widget.label.clone()))
        else {
            return;
        };

        container.remove(&label);
        let entry = gtk::Entry::new();
        entry.set_text(&item.filename);
        gtk::prelude::EntryExt::set_alignment(&entry, 0.5);
        entry.set_width_chars((item.filename.chars().count() as i32).clamp(8, 30));
        entry.set_max_width_chars(30);
        entry.set_hexpand(true);
        entry.add_css_class("desk-rename-entry");

        let error = gtk::Label::new(None);
        error.add_css_class("desk-rename-error");
        error.set_wrap(true);
        error.set_visible(false);

        let edit_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        edit_box.set_halign(Align::Fill);
        edit_box.append(&entry);
        edit_box.append(&error);
        container.append(&edit_box);

        let (start, end) = stem_range(&item.filename);
        *self.editing.borrow_mut() = Some(Editing {
            filename: item.filename.clone(),
            container,
            label,
            entry: entry.clone(),
            edit_box,
            error,
        });

        let weak = Rc::downgrade(self);
        entry.connect_activate(move |_| {
            if let Some(view) = weak.upgrade() {
                view.finish_rename(true);
            }
        });

        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        focus.connect_leave(move |_| {
            if let Some(view) = weak.upgrade() {
                view.finish_rename(true);
            }
        });
        entry.add_controller(focus);

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                if let Some(view) = weak.upgrade() {
                    view.cancel_rename();
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        entry.add_controller(keys);

        entry.grab_focus();
        entry.select_region(start as i32, end as i32);
    }

    fn finish_rename(self: &Rc<Self>, commit: bool) {
        if !commit {
            self.cancel_rename();
            return;
        }

        let (filename, new_name) = {
            let editing = self.editing.borrow();
            let Some(editing) = editing.as_ref() else {
                return;
            };
            (editing.filename.clone(), editing.entry.text().to_string())
        };

        if new_name.is_empty()
            || new_name == "."
            || new_name == ".."
            || new_name.contains('/')
            || new_name.contains('\0')
        {
            self.rename_error("Enter a valid file name");
            return;
        }
        if new_name == filename {
            self.cancel_rename();
            return;
        }
        let target = self.model.dir().join(&new_name);
        if path_exists(&target) {
            self.rename_error("A file with that name already exists");
            return;
        }

        let editing = self.editing.borrow_mut().take();
        let Some(editing) = editing else {
            return;
        };
        self.root.grab_focus();
        editing.container.remove(&editing.edit_box);
        editing.container.append(&editing.label);
        self.flush_deferred_relayout();

        let source = self.model.dir().join(&filename);
        match transfer::rename_noreplace(&source, &target) {
            Ok(()) => {
                self.apply_rename_success(&filename, &new_name);
                self.model.reload();
            }
            Err(err) => {
                eprintln!("hypr-desk: rename failed: {err}");
                self.show_error("Rename failed", &err.to_string());
            }
        }
    }

    fn rename_error(&self, message: &str) {
        let editing = self.editing.borrow();
        let Some(editing) = editing.as_ref() else {
            return;
        };
        editing.error.set_text(message);
        editing.error.set_visible(true);
        editing.entry.add_css_class("error");
        editing.entry.grab_focus();
    }

    fn cancel_rename(&self) {
        let editing = self.editing.borrow_mut().take();
        self.root.grab_focus();
        if let Some(editing) = editing {
            editing.container.remove(&editing.edit_box);
            editing.container.append(&editing.label);
        }
        self.flush_deferred_relayout();
    }

    fn rename_selected_overlay(self: &Rc<Self>) {
        let selection = self.selection.borrow().clone();
        if let [filename] = selection.as_slice() {
            self.start_overlay_rename(filename);
        } else {
            self.close_panel();
        }
    }

    fn start_overlay_rename(self: &Rc<Self>, filename: &str) {
        if self.overlay_edit.borrow().is_some() {
            return;
        }
        let Some(item) = self.model.item(filename) else {
            self.close_panel();
            return;
        };
        let Some(cell) = self.assignments.borrow().get(filename).copied() else {
            self.close_panel();
            return;
        };
        let Some(geometry) = *self.geometry.borrow() else {
            self.close_panel();
            return;
        };

        if !self.panel_open() {
            self.open_panel(geometry.cell_w - 8);
        }
        let panel = self.panel();
        while let Some(child) = panel.first_child() {
            panel.remove(&child);
        }
        panel.remove_css_class("desk-menu");
        panel.add_css_class("desk-rename-overlay");

        let Some((cell_x, cell_y)) = geometry.page_position(cell.0, cell.1, self.page.get()) else {
            self.close_panel();
            return;
        };
        panel.set_size_request(geometry.cell_w - 8, -1);
        panel.set_margin_start(cell_x + 4);
        panel.set_margin_top(cell_y + geometry.icon_size + 6);

        let max_chars = ((geometry.cell_w - 20) / 7).clamp(8, 30);
        let entry = gtk::Entry::new();
        entry.set_text(&item.filename);
        gtk::prelude::EntryExt::set_alignment(&entry, 0.5);
        entry.set_width_chars(max_chars);
        entry.set_max_width_chars(max_chars);
        entry.set_size_request(geometry.cell_w - 12, -1);
        entry.set_hexpand(true);
        entry.add_css_class("desk-rename-entry");

        let error = gtk::Label::new(None);
        error.add_css_class("desk-rename-error");
        error.set_wrap(true);
        error.set_max_width_chars(max_chars);
        error.set_visible(false);

        let edit_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        edit_box.set_halign(Align::Fill);
        edit_box.append(&entry);
        edit_box.append(&error);
        panel.append(&edit_box);

        let (start, end) = stem_range(&item.filename);
        *self.overlay_edit.borrow_mut() = Some(OverlayEdit {
            filename: item.filename.clone(),
            entry: entry.clone(),
            error,
            select: (start as i32, end as i32),
            initial_focus: Cell::new(true),
        });

        let weak = Rc::downgrade(self);
        entry.connect_activate(move |_| {
            if let Some(view) = weak.upgrade() {
                view.finish_overlay_rename(true);
            }
        });

        let focus = gtk::EventControllerFocus::new();
        let weak = Rc::downgrade(self);
        focus.connect_leave(move |_| {
            if let Some(view) = weak.upgrade() {
                view.finish_overlay_rename(true);
            }
        });
        entry.add_controller(focus);

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, _| {
            if key == gdk::Key::Escape {
                if let Some(view) = weak.upgrade() {
                    view.cancel_overlay_rename();
                }
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        entry.add_controller(keys);

        entry.grab_focus();
        entry.select_region(start as i32, end as i32);
        let deferred_entry = entry.clone();
        glib::idle_add_local_once(move || {
            if deferred_entry.root().is_some() {
                deferred_entry.grab_focus();
                deferred_entry.select_region(start as i32, end as i32);
            }
        });
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(std::time::Duration::from_millis(100), move || {
            if let Some(view) = weak.upgrade() {
                view.focus_overlay_entry();
            }
        });
    }

    fn focus_overlay_entry(&self) {
        if let Some(overlay) = self.overlay_edit.borrow().as_ref() {
            overlay.entry.grab_focus();
            if overlay.initial_focus.replace(false) {
                overlay
                    .entry
                    .select_region(overlay.select.0, overlay.select.1);
            }
        }
    }

    fn overlay_rename_error(&self, message: &str) {
        let overlay = self.overlay_edit.borrow();
        let Some(overlay) = overlay.as_ref() else {
            return;
        };
        overlay.error.set_text(message);
        overlay.error.set_visible(true);
        overlay.entry.add_css_class("error");
        overlay.entry.grab_focus();
    }

    fn finish_overlay_rename(self: &Rc<Self>, commit: bool) {
        if !commit {
            self.cancel_overlay_rename();
            return;
        }

        let (filename, new_name) = {
            let overlay = self.overlay_edit.borrow();
            let Some(overlay) = overlay.as_ref() else {
                return;
            };
            (overlay.filename.clone(), overlay.entry.text().to_string())
        };
        if !path_exists(&self.model.dir().join(&filename)) {
            self.cancel_overlay_rename();
            self.show_error("Rename cancelled", "The item no longer exists.");
            return;
        }

        if new_name.is_empty()
            || new_name == "."
            || new_name == ".."
            || new_name.contains('/')
            || new_name.contains('\0')
        {
            self.overlay_rename_error("Enter a valid file name");
            return;
        }
        if new_name == filename {
            self.cancel_overlay_rename();
            return;
        }
        let target = self.model.dir().join(&new_name);
        if path_exists(&target) {
            self.overlay_rename_error("A file with that name already exists");
            return;
        }

        if self.overlay_edit.borrow_mut().take().is_none() {
            return;
        }
        self.close_panel();

        let source = self.model.dir().join(&filename);
        match transfer::rename_noreplace(&source, &target) {
            Ok(()) => {
                self.apply_rename_success(&filename, &new_name);
                self.model.reload();
            }
            Err(err) => {
                eprintln!("hypr-desk: rename failed: {err}");
                self.show_error("Rename failed", &err.to_string());
            }
        }
    }

    fn cancel_overlay_rename(self: &Rc<Self>) {
        if self.overlay_edit.borrow_mut().take().is_some() {
            self.close_panel();
        }
    }

    fn show_menu_wait(&self, text: &str) {
        let panel = self.panel();
        while let Some(child) = panel.first_child() {
            panel.remove(&child);
        }
        self.menu_heading(text);
        panel.set_size_request(220, -1);
        self.place_panel();
    }

    fn flush_deferred_relayout(&self) {
        if self.deferred_relayout.take() {
            self.relayout();
        }
    }

    fn apply_rename_success(&self, old_name: &str, new_name: &str) {
        if let Some(host) = self.host.upgrade() {
            host.migrate_rename(old_name, new_name);
            return;
        }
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
        self.note_rename(old_name, new_name);
        println!("hypr-desk: renamed {old_name} -> {new_name}");
    }

    pub fn note_rename(&self, old_name: &str, new_name: &str) {
        {
            let mut selection = self.selection.borrow_mut();
            for filename in selection.iter_mut() {
                if filename == old_name {
                    *filename = new_name.to_string();
                }
            }
        }
        if self.anchor.borrow().as_deref() == Some(old_name) {
            *self.anchor.borrow_mut() = Some(new_name.to_string());
        }
        // The model reload that follows the rename performs the relayout, so
        // the selection is not pruned against the old filename set here.
    }

    fn process_pending_edit(self: &Rc<Self>) {
        let Some((filename, requested_at)) = self.pending_edit.borrow().clone() else {
            return;
        };
        if requested_at.elapsed() >= PENDING_EDIT_LIFETIME {
            self.pending_edit.borrow_mut().take();
            return;
        }
        if self.widgets.borrow().contains_key(&filename) {
            self.pending_edit.borrow_mut().take();
            self.select_only(&filename);
            self.anchor.replace(Some(filename.clone()));
            let overlay = self.pending_overlay_edit.replace(false) && self.panel_open();
            if overlay {
                self.start_overlay_rename(&filename);
            } else {
                self.start_rename(&filename);
            }
        }
    }

    fn open_selection(self: &Rc<Self>) {
        let filenames = self.selection.borrow().clone();
        if filenames.is_empty() {
            return;
        }
        self.open_by_filenames(&filenames);
    }

    fn open_by_filenames(self: &Rc<Self>, filenames: &[String]) {
        for item in self.model.items_by_filenames(filenames) {
            self.open_item(&item);
        }
    }

    fn open_item(self: &Rc<Self>, item: &DesktopItem) {
        if item.content_type == "application/x-desktop"
            && let Some(path) = item.file.path()
        {
            self.open_launcher(item, &path);
            return;
        }

        let uri = item.file.uri().to_string();
        let uri_label = uri.clone();
        let weak = Rc::downgrade(self);
        gio::AppInfo::launch_default_for_uri_async(
            &uri,
            None::<&gio::AppLaunchContext>,
            None::<&gio::Cancellable>,
            move |result| {
                if let Err(err) = result
                    && let Some(view) = weak.upgrade()
                {
                    view.show_error(
                        "Open failed",
                        &format!("{}: {err}", transfer::redact_uri(&uri_label)),
                    );
                }
            },
        );
    }

    fn open_launcher(self: &Rc<Self>, item: &DesktopItem, path: &Path) {
        match self.trust.is_trusted(path) {
            Ok(true) => {
                self.launch_desktop(path);
            }
            Ok(false) => self.show_launcher_dialog(item, path),
            Err(err) => self.show_error("Launcher blocked", &err),
        }
    }

    fn launch_desktop(self: &Rc<Self>, path: &Path) {
        let Some(app) = gio_unix::DesktopAppInfo::from_filename(path) else {
            self.show_error("Launch failed", "The launcher could not be parsed.");
            return;
        };
        if let Err(err) = app.launch_uris(&[], None::<&gio::AppLaunchContext>) {
            self.show_error("Launch failed", &err.to_string());
        }
    }

    fn trust_and_launch(self: &Rc<Self>, path: &Path) {
        match self.trust.trust(path) {
            Ok(()) => self.launch_desktop(path),
            Err(err) => self.show_error("Could not trust launcher", &err),
        }
    }

    fn open_as_text(self: &Rc<Self>, path: &Path) {
        let uri = gio::File::for_path(path).uri().to_string();
        let uri_label = uri.clone();
        let weak = Rc::downgrade(self);
        gio::AppInfo::launch_default_for_uri_async(
            &uri,
            None::<&gio::AppLaunchContext>,
            None::<&gio::Cancellable>,
            move |result| {
                if let Err(err) = result
                    && let Some(view) = weak.upgrade()
                {
                    view.show_error("Open as Text failed", &format!("{uri_label}: {err}"));
                }
            },
        );
    }

    fn show_launcher_dialog(self: &Rc<Self>, item: &DesktopItem, path: &Path) {
        let exec = gio_unix::DesktopAppInfo::from_filename(path)
            .and_then(|app| app.string("Exec"))
            .map(|exec| exec.to_string())
            .unwrap_or_else(|| "(missing Exec line)".to_string());
        let (x, y) = self.pointer.get();
        self.menu_anchor.set((x, y));
        self.open_panel(380);
        self.menu_heading("Untrusted launcher");
        let name = gtk::Label::new(Some(&format!("{} ({})", item.name, item.filename)));
        name.set_xalign(0.0);
        name.set_wrap(true);
        name.set_max_width_chars(54);
        self.panel().append(&name);
        let warning = gtk::Label::new(Some(
            "This launcher can run commands with your user privileges. Review the command before allowing it.",
        ));
        warning.set_xalign(0.0);
        warning.set_wrap(true);
        warning.set_max_width_chars(54);
        warning.add_css_class("dim-label");
        self.panel().append(&warning);
        let exec_label = gtk::Label::new(Some(&format!("Exec: {exec}")));
        exec_label.set_xalign(0.0);
        exec_label.set_wrap(true);
        exec_label.set_selectable(true);
        exec_label.set_max_width_chars(54);
        exec_label.add_css_class("desk-launcher-exec");
        self.panel().append(&exec_label);
        self.menu_separator();

        let text_path = path.to_path_buf();
        self.menu_button("Open as Text", true, move |view| {
            view.open_as_text(&text_path);
        });
        let once_path = path.to_path_buf();
        self.menu_button("Launch Once", true, move |view| {
            view.launch_desktop(&once_path);
        });
        let trust_path = path.to_path_buf();
        self.menu_button("Trust and Launch", true, move |view| {
            view.trust_and_launch(&trust_path);
        });
        self.menu_button("Cancel", true, |view| view.close_panel());
        self.place_panel();
    }

    fn open_desktop_folder(self: &Rc<Self>) {
        let uri = gio::File::for_path(self.model.dir()).uri().to_string();
        let weak = Rc::downgrade(self);
        gio::AppInfo::launch_default_for_uri_async(
            &uri,
            None::<&gio::AppLaunchContext>,
            None::<&gio::Cancellable>,
            move |result| {
                if let Err(err) = result
                    && let Some(view) = weak.upgrade()
                {
                    view.show_error("Open Desktop failed", &err.to_string());
                }
            },
        );
    }

    fn trash_selection(self: &Rc<Self>) {
        let filenames = self.selection.borrow().clone();
        if filenames.is_empty() {
            return;
        }
        let items = self.model.items_by_filenames(&filenames);
        let pending = Rc::new(Cell::new(items.len()));
        for item in items {
            let weak = Rc::downgrade(self);
            let pending = pending.clone();
            item.file.trash_async(
                glib::Priority::DEFAULT,
                None::<&gio::Cancellable>,
                move |result| {
                    if let Err(err) = result {
                        eprintln!("hypr-desk: cannot trash {}: {err}", item.filename);
                        if let Some(view) = weak.upgrade() {
                            let (x, y) = view.pointer.get();
                            view.show_message(
                                "Move to Trash failed",
                                &format!("{}: {err}", item.filename),
                                x,
                                y,
                            );
                        }
                    }
                    let left = pending.get().saturating_sub(1);
                    pending.set(left);
                    if left == 0
                        && let Some(view) = weak.upgrade()
                    {
                        view.clear_selection();
                        view.model.reload();
                    }
                },
            );
        }
    }

    fn set_clipboard(&self, cut: bool) {
        let paths: Vec<PathBuf> = self
            .selected_items()
            .into_iter()
            .filter_map(|item| item.file.path())
            .collect();
        if paths.is_empty() {
            return;
        }
        println!(
            "hypr-desk: {} {} items",
            if cut { "cut" } else { "copied" },
            paths.len()
        );
        let files: Vec<gio::File> = paths.iter().map(gio::File::for_path).collect();
        if let Some(display) = gdk::Display::default() {
            let provider = file_content_provider(&files);
            if let Err(err) = display.clipboard().set_content(Some(&provider)) {
                eprintln!("hypr-desk: cannot set clipboard: {err}");
            }
        }
        *self.clipboard.borrow_mut() = Some(Clipboard { cut, paths });
    }

    fn paste(self: &Rc<Self>) {
        let Some(clipboard) = self.clipboard.borrow().clone() else {
            return;
        };
        if clipboard.paths.is_empty() {
            return;
        }
        let dir = self.model.dir().to_path_buf();
        let sources = clipboard
            .paths
            .iter()
            .map(|source| Source::Local(source.clone()))
            .collect();
        match transfer::plan_transfer(sources, &dir, clipboard.cut) {
            Ok(plan) => {
                if let Some(batch) = self.start_transfer_plan(plan)
                    && clipboard.cut
                {
                    self.cut_transfers.borrow_mut().insert(batch);
                }
            }
            Err(err) => self.show_error("Paste failed", &err),
        }
    }

    fn import_files(
        self: &Rc<Self>,
        files: Vec<gio::File>,
        destination: PathBuf,
        move_files: bool,
    ) -> bool {
        if destination != self.model.dir()
            && std::fs::symlink_metadata(&destination)
                .map(|metadata| metadata.file_type().is_symlink())
                .unwrap_or(false)
        {
            self.show_error(
                "Drop failed",
                "Folder links are not supported as drop targets.",
            );
            return false;
        }
        let sources = files
            .into_iter()
            .map(|file| match file.path() {
                Some(path) => Source::Local(path),
                None => Source::Remote(file),
            })
            .collect();
        match transfer::plan_transfer(sources, &destination, move_files) {
            Ok(plan) => {
                let _ = self.start_transfer_plan(plan);
                true
            }
            Err(err) => {
                self.show_error("Drop failed", &err);
                false
            }
        }
    }

    fn start_transfer_plan(self: &Rc<Self>, plan: transfer::TransferPlan) -> Option<u64> {
        let total_items = plan.items.len();
        let has_directory = plan.has_directory;
        let moving = plan
            .items
            .iter()
            .any(|item| item.action == transfer::TransferAction::Move);
        let verb = if moving { "Moving" } else { "Copying" };
        let weak = Rc::downgrade(self);
        let observer: Rc<dyn Fn(TransferEvent)> = Rc::new(move |event| {
            if let Some(view) = weak.upgrade() {
                view.on_transfer_event(event);
            }
        });
        match self.transfers.start(plan, observer) {
            Ok(batch) => {
                self.active_transfers.borrow_mut().insert(
                    batch,
                    ActiveTransfer {
                        total_items,
                        completed_items: 0,
                        bytes: 0,
                        total_bytes: 0,
                        has_directory,
                        verb,
                    },
                );
                self.toast_label
                    .set_text(&format!("{verb} {total_items} item(s)…"));
                self.toast_progress.set_fraction(0.0);
                self.show_toast(&format!("{verb} {total_items} item(s)…"));
                println!("hypr-desk: transfer {batch} started ({total_items} items)");
                Some(batch)
            }
            Err(err) => {
                self.show_error("Transfer failed", &err);
                None
            }
        }
    }

    fn on_transfer_event(self: &Rc<Self>, event: TransferEvent) {
        match event {
            TransferEvent::Started { batch, total_items } => {
                if let Some(active) = self.active_transfers.borrow_mut().get_mut(&batch) {
                    active.total_items = total_items;
                }
                self.update_transfer_toast();
            }
            TransferEvent::Measured { batch, total_bytes } => {
                if let Some(active) = self.active_transfers.borrow_mut().get_mut(&batch) {
                    active.total_bytes = total_bytes;
                }
                self.update_transfer_toast();
            }
            TransferEvent::Progress {
                batch,
                bytes,
                total_bytes,
                completed_items,
                total_items,
            } => {
                if let Some(active) = self.active_transfers.borrow_mut().get_mut(&batch) {
                    active.bytes = bytes;
                    active.total_bytes = total_bytes;
                    active.completed_items = completed_items;
                    active.total_items = total_items;
                }
                self.update_transfer_toast();
            }
            TransferEvent::Finished { batch, outcome } => {
                self.active_transfers.borrow_mut().remove(&batch);
                if outcome.failed == 0
                    && self.cut_transfers.borrow_mut().remove(&batch)
                    && self.cut_transfers.borrow().is_empty()
                    && self
                        .clipboard
                        .borrow()
                        .as_ref()
                        .is_some_and(|clip| clip.cut)
                {
                    self.clipboard.borrow_mut().take();
                }
                println!(
                    "hypr-desk: transfer {batch} finished: {} completed, {} failed, cancelled={}",
                    outcome.completed, outcome.failed, outcome.cancelled
                );
                if !outcome.errors.is_empty() {
                    let mut message = outcome.errors.join("\n");
                    if message.len() > 900 {
                        message.truncate(900);
                        message.push('…');
                    }
                    self.show_error("Transfer incomplete", &message);
                } else if outcome.cancelled {
                    self.show_error("Transfer cancelled", "The remaining items were not moved.");
                }
                self.model.reload();
                self.update_transfer_toast();
            }
        }
    }

    fn update_transfer_toast(&self) {
        let active = self.active_transfers.borrow();
        if active.is_empty() {
            self.hide_toast();
            return;
        }
        let mut bytes = 0u64;
        let mut total_bytes = 0u64;
        let mut completed = 0usize;
        let mut total = 0usize;
        let mut has_directory = false;
        let mut moving = false;
        for transfer in active.values() {
            bytes = bytes.saturating_add(transfer.bytes);
            total_bytes = total_bytes.saturating_add(transfer.total_bytes);
            completed = completed.saturating_add(transfer.completed_items);
            total = total.saturating_add(transfer.total_items);
            has_directory |= transfer.has_directory;
            moving |= transfer.verb == "Moving";
        }
        let fraction = if total_bytes > 0 {
            bytes as f64 / total_bytes as f64
        } else if total > 0 {
            completed as f64 / total as f64
        } else {
            0.0
        };
        let verb = if moving { "Moving" } else { "Copying" };
        let label = if active.len() > 1 {
            format!("{verb} {} items…", total.saturating_sub(completed))
        } else if has_directory {
            format!("{verb} folders…")
        } else {
            format!("{verb} {} item(s)…", total.saturating_sub(completed))
        };
        self.toast_label.set_text(&label);
        self.toast_progress.set_fraction(fraction.clamp(0.0, 1.0));
        self.toast_cancel.set_visible(true);
        if self.toast_window.borrow().is_none() {
            self.show_toast(&label);
        } else if let Some(window) = self.toast_window.borrow().as_ref() {
            window.present();
        }
        self.toast.set_visible(true);
    }

    fn cancel_active_transfers(&self) {
        let batches: Vec<u64> = self.active_transfers.borrow().keys().copied().collect();
        for batch in batches {
            self.transfers.cancel(batch);
        }
    }

    fn show_toast(&self, text: &str) {
        if self.toast_window.borrow().is_none() {
            let window = gtk::Window::new();
            window.add_css_class("desk-toast-window");
            window.set_decorated(false);
            window.init_layer_shell();
            window.set_layer(Layer::Overlay);
            window.set_namespace(Some("hypr-desk-toast"));
            window.set_monitor(Some(&self.monitor));
            window.set_keyboard_mode(KeyboardMode::None);
            window.set_exclusive_zone(0);
            window.set_default_size(340, 80);
            window.set_size_request(340, 80);
            for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
                window.set_anchor(edge, true);
            }
            let top = (self.size.get().1 - 80 - 24).max(0);
            window.set_margin(Edge::Top, top);
            window.set_margin(Edge::Bottom, 24);
            self.toast.set_halign(Align::Center);
            self.toast.set_valign(Align::Center);
            window.set_child(Some(&self.toast));
            *self.toast_window.borrow_mut() = Some(window);
        }
        self.toast_label.set_text(text);
        self.toast_progress.set_fraction(0.0);
        self.toast.set_visible(true);
        if let Some(window) = self.toast_window.borrow().as_ref() {
            window.present();
        }
    }

    fn hide_toast(&self) {
        self.toast_cancel.set_visible(false);
        if let Some(window) = self.toast_window.borrow().as_ref() {
            window.set_visible(false);
        }
    }

    fn create_folder(self: &Rc<Self>) {
        let dir = self.model.dir().to_path_buf();
        let name = unique_new_name(&dir, "New Folder", None);
        let file = gio::File::for_path(dir.join(&name));
        let weak = Rc::downgrade(self);
        file.make_directory_async(
            glib::Priority::DEFAULT,
            None::<&gio::Cancellable>,
            move |result| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(()) => {
                        view.pending_edit.replace(Some((name, Instant::now())));
                        view.model.reload();
                    }
                    Err(err) => {
                        eprintln!("hypr-desk: cannot create folder: {err}");
                        view.pending_overlay_edit.set(false);
                        view.close_panel();
                        let (x, y) = view.pointer.get();
                        view.show_message("New Folder failed", &err.to_string(), x, y);
                    }
                }
            },
        );
    }

    fn create_text_file(self: &Rc<Self>) {
        let dir = self.model.dir().to_path_buf();
        let name = unique_new_name(&dir, "New Text File", Some("txt"));
        let file = gio::File::for_path(dir.join(&name));
        let weak = Rc::downgrade(self);
        file.create_async(
            gio::FileCreateFlags::NONE,
            glib::Priority::DEFAULT,
            None::<&gio::Cancellable>,
            move |result| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                match result {
                    Ok(stream) => {
                        if let Err(err) = stream.close(None::<&gio::Cancellable>) {
                            eprintln!("hypr-desk: cannot close new text file: {err}");
                        }
                        view.pending_edit.replace(Some((name, Instant::now())));
                        view.model.reload();
                    }
                    Err(err) => {
                        eprintln!("hypr-desk: cannot create text file: {err}");
                        view.pending_overlay_edit.set(false);
                        view.close_panel();
                        let (x, y) = view.pointer.get();
                        view.show_message("New Text File failed", &err.to_string(), x, y);
                    }
                }
            },
        );
    }

    fn set_sort(&self, sort: SortMode) {
        if let Some(host) = self.host.upgrade() {
            host.set_sort(sort);
            return;
        }
        let config = {
            let mut settings = self.settings.borrow_mut();
            settings.sort = sort;
            settings.config()
        };
        self.persistence.save_config_debounced(&config);
        self.clean_up();
        println!("hypr-desk: sort = {sort:?}");
    }

    fn selected_items(&self) -> Vec<DesktopItem> {
        self.model
            .items_by_filenames(&self.selection.borrow().clone())
    }

    fn install_actions(self: &Rc<Self>) {
        let group = gio::SimpleActionGroup::new();
        add_action(&group, self, "open", |view| view.open_selection());
        add_action(&group, self, "open-with", |view| {
            let (x, y) = view.pointer.get();
            view.show_open_with(x, y);
        });
        add_action(&group, self, "rename", |view| view.rename_selected());
        add_action(&group, self, "trash", |view| view.trash_selection());
        add_action(&group, self, "copy", |view| view.set_clipboard(false));
        add_action(&group, self, "cut", |view| view.set_clipboard(true));
        add_action(&group, self, "paste", |view| view.paste());
        add_action(&group, self, "properties", |view| {
            let (x, y) = view.pointer.get();
            view.show_properties(x, y);
        });
        add_action(&group, self, "new-folder", |view| view.create_folder());
        add_action(&group, self, "new-text-file", |view| {
            view.create_text_file()
        });
        add_action(&group, self, "sort-name", |view| {
            view.set_sort(SortMode::Name)
        });
        add_action(&group, self, "sort-kind", |view| {
            view.set_sort(SortMode::Kind)
        });
        add_action(&group, self, "sort-modified", |view| {
            view.set_sort(SortMode::Modified)
        });
        add_action(&group, self, "sort-size", |view| {
            view.set_sort(SortMode::Size)
        });
        add_action(&group, self, "clean-up", |view| view.clean_up());
        add_action(&group, self, "open-desktop", |view| {
            view.open_desktop_folder()
        });
        self.root.insert_action_group("view", Some(&group));
    }

    fn show_empty_menu(self: &Rc<Self>, x: f64, y: f64) {
        self.menu_anchor.set((x, y));
        self.build_empty_menu(MenuPage::Empty);
    }

    fn build_empty_menu(self: &Rc<Self>, page: MenuPage) {
        self.open_panel(220);

        match page {
            MenuPage::Empty => {
                self.menu_button("New Folder", false, |view| {
                    view.pending_overlay_edit.set(true);
                    view.show_menu_wait("Creating New Folder…");
                    view.activate("view.new-folder", None);
                });
                self.menu_button("New Text File", false, |view| {
                    view.pending_overlay_edit.set(true);
                    view.show_menu_wait("Creating New Text File…");
                    view.activate("view.new-text-file", None);
                });
                if self.clipboard.borrow().is_some() {
                    self.menu_action_button("Paste", "view.paste");
                }
                self.menu_separator();
                self.menu_submenu_button("Sort By", MenuPage::Sort);
                self.menu_action_button("Clean Up", "view.clean-up");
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
                self.menu_action_button("Open Desktop Folder", "view.open-desktop");
            }
            MenuPage::Sort => {
                self.menu_back_button(MenuPage::Empty);
                self.menu_heading("Sort By");
                let current = self.settings.borrow().sort;
                for (sort, label, action) in [
                    (SortMode::Name, "Name", "view.sort-name"),
                    (SortMode::Kind, "Kind", "view.sort-kind"),
                    (SortMode::Modified, "Date Modified", "view.sort-modified"),
                    (SortMode::Size, "Size", "view.sort-size"),
                ] {
                    let action = action.to_string();
                    self.menu_choice_button(label, current == sort, move |view| {
                        view.activate(&action, None);
                    });
                }
            }
            MenuPage::IconSize => {
                self.menu_back_button(MenuPage::Empty);
                self.menu_heading("Icon Size");
                let current = self.settings.borrow().icon_size;
                for size in [32, 48, 64, 96, 128, 160] {
                    let target = size.to_variant();
                    self.menu_choice_button(&size.to_string(), current == size, move |view| {
                        view.activate("app.set-size", Some(&target));
                    });
                }
            }
        }

        self.place_panel();
    }

    fn show_item_menu(self: &Rc<Self>, x: f64, y: f64) {
        self.menu_anchor.set((x, y));
        self.open_panel(220);
        self.menu_action_button("Open", "view.open");
        self.menu_action_button("Open With…", "view.open-with");
        self.menu_button("Rename", false, |view| view.rename_selected_overlay());
        self.menu_action_button("Move to Trash", "view.trash");
        self.menu_separator();
        self.menu_action_button("Copy", "view.copy");
        self.menu_action_button("Cut", "view.cut");
        self.menu_separator();
        self.menu_action_button("Properties", "view.properties");
        self.place_panel();
    }

    fn panel(&self) -> gtk::Box {
        self.menu_panel
            .borrow()
            .as_ref()
            .cloned()
            .expect("menu panel missing")
    }

    fn open_panel(self: &Rc<Self>, width: i32) {
        self.clear_hover();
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

            let overlay = gtk::Overlay::new();
            overlay.set_child(Some(&scrim));
            overlay.add_overlay(&panel);
            window.set_child(Some(&overlay));

            let weak = Rc::downgrade(self);
            let dismiss = gtk::GestureClick::new();
            dismiss.connect_pressed(move |_, _, _, _| {
                if let Some(view) = weak.upgrade() {
                    if view.overlay_edit.borrow().is_some() {
                        view.finish_overlay_rename(true);
                    } else {
                        view.close_panel();
                    }
                }
            });
            scrim.add_controller(dismiss);

            let weak = Rc::downgrade(self);
            window.connect_is_active_notify(move |window| {
                if window.is_active()
                    && let Some(view) = weak.upgrade()
                {
                    view.focus_overlay_entry();
                }
            });

            let weak = Rc::downgrade(self);
            let keys = gtk::EventControllerKey::new();
            keys.set_propagation_phase(gtk::PropagationPhase::Capture);
            keys.connect_key_pressed(move |_, key, _, _| {
                if key == gdk::Key::Escape {
                    if let Some(view) = weak.upgrade() {
                        if view.overlay_edit.borrow().is_some() {
                            view.cancel_overlay_rename();
                        } else {
                            view.close_panel();
                        }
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
            panel
        };

        while let Some(child) = panel.first_child() {
            panel.remove(&child);
        }
        panel.set_size_request(width, -1);
    }

    fn place_panel(&self) {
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
    }

    fn close_panel(self: &Rc<Self>) {
        if !self.menu_open.replace(false) {
            return;
        }
        self.pending_overlay_edit.set(false);
        self.overlay_edit.borrow_mut().take();
        let window = self.menu_window.borrow_mut().take();
        self.menu_panel.borrow_mut().take();
        let weak = Rc::downgrade(self);
        if let Some(window) = window {
            window.set_visible(false);
            glib::idle_add_local_once(move || {
                window.destroy();
                if let Some(view) = weak.upgrade()
                    && !view.panel_open()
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

    fn focus_desktop(&self) {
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

    fn panel_open(&self) -> bool {
        self.menu_open.get()
    }

    fn activate(&self, action: &str, target: Option<&glib::Variant>) {
        if let Err(err) = self.root.activate_action(action, target) {
            eprintln!("hypr-desk: cannot activate {action}: {err}");
        }
    }

    fn menu_button(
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
        let check = gtk::Label::new(Some(if checked { "✓" } else { " " }));
        check.add_css_class("desk-menu-check");
        check.set_size_request(18, -1);
        check.set_xalign(0.5);
        check.set_hexpand(false);

        let text = gtk::Label::new(Some(label));
        text.set_xalign(0.0);
        text.set_hexpand(true);

        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&check);
        row.append(&text);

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
        self.panel().append(&button);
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
                let point = view.pointer.get();
                view.menu_anchor.set(point);
                view.build_empty_menu(page);
            }
        });
        self.panel().append(&button);
    }

    fn menu_back_button(self: &Rc<Self>, page: MenuPage) {
        self.menu_button("‹ Back", false, move |view| {
            let point = view.pointer.get();
            view.menu_anchor.set(point);
            view.build_empty_menu(page);
        });
    }

    fn menu_heading(&self, text: &str) {
        let label = gtk::Label::new(Some(text));
        label.add_css_class("desk-menu-heading");
        label.set_xalign(0.0);
        self.panel().append(&label);
    }

    fn menu_separator(&self) {
        let separator = gtk::Separator::new(gtk::Orientation::Horizontal);
        separator.add_css_class("desk-menu-separator");
        self.panel().append(&separator);
    }

    fn show_open_with(self: &Rc<Self>, x: f64, y: f64) {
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

        self.menu_anchor.set((x, y));
        self.open_panel(340);
        self.menu_heading("Open With…");

        let list = gtk::ListBox::new();
        list.add_css_class("desk-open-with");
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
            label.set_ellipsize(pango::EllipsizeMode::End);
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            row.append(&image);
            row.append(&label);
            let button = gtk::Button::new();
            button.set_child(Some(&row));
            button.add_css_class("desk-menu-item");
            button.set_halign(Align::Fill);

            let files: Vec<gio::File> = items.iter().map(|item| item.file.clone()).collect();
            let uris: Vec<String> = files.iter().map(|file| file.uri().to_string()).collect();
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
                    if let Err(err) = result {
                        view.show_error("Open With failed", &err.to_string());
                    }
                    view.close_panel();
                }
            });
            list.append(&button);
        }

        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_child(Some(&list));
        scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scrolled.set_min_content_height(120);
        scrolled.set_max_content_height(420);
        scrolled.set_size_request(320, -1);
        self.panel().append(&scrolled);
        self.place_panel();
    }

    fn show_properties(self: &Rc<Self>, x: f64, y: f64) {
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

        self.menu_anchor.set((x, y));
        self.open_panel(300);
        self.menu_heading("Properties");
        property_row(&self.panel(), "Name", &name);
        property_row(&self.panel(), "Type", &kind);
        property_row(&self.panel(), "Size", &format_size(total_size));
        property_row(&self.panel(), "Modified", &format_time(modified));
        self.place_panel();
    }

    pub fn show_error(self: &Rc<Self>, title: &str, body: &str) {
        let (x, y) = self.pointer.get();
        self.show_message(title, body, x, y);
    }

    fn show_message(self: &Rc<Self>, title: &str, body: &str, x: f64, y: f64) {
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

impl GridGeometry {
    fn new(width: i32, height: i32, icon_size: i32, font_size: i32, padding: i32) -> Self {
        let pad_x = (icon_size / 4).max(12);
        let pad_y = (icon_size / 8).max(8);
        let label_height = (font_size * 2 + 10).max(24);
        let cell_w = icon_size + pad_x * 2;
        let cell_h = icon_size + 6 + label_height + pad_y * 2;
        let usable_w = (width - padding * 2).max(cell_w);
        let usable_h = (height - padding * 2).max(cell_h);
        let columns = (usable_w / cell_w).max(1) as usize;
        let rows = (usable_h / cell_h).max(1) as usize;
        Self {
            cell_w,
            cell_h,
            columns,
            rows,
            icon_size,
            label_height,
            font_size,
            padding,
        }
    }

    fn position(&self, column: usize, row: usize) -> (i32, i32) {
        (
            self.padding + column as i32 * self.cell_w,
            self.padding + row as i32 * self.cell_h,
        )
    }

    fn cell_for_index(&self, index: usize) -> (usize, usize) {
        (index % self.columns, index / self.columns)
    }

    fn page_of(&self, row: usize) -> usize {
        row / self.rows
    }

    fn page_position(&self, column: usize, row: usize, page: usize) -> Option<(i32, i32)> {
        if column >= self.columns || self.page_of(row) != page {
            return None;
        }
        Some(self.position(column, row % self.rows))
    }
}

type AssignmentMap = HashMap<String, (usize, usize)>;
type FixedPositionList = Vec<(String, [i32; 2])>;

fn compute_assignments(
    items: &[DesktopItem],
    geometry: &GridGeometry,
    stored: &HashMap<String, [i32; 2]>,
    reserved: &HashSet<String>,
) -> (AssignmentMap, FixedPositionList) {
    let mut assigned = HashMap::new();
    let mut occupied = HashSet::new();

    for item in items {
        let Some(position) = stored.get(&item.filename) else {
            continue;
        };
        if position[0] < 0 || position[1] < 0 {
            continue;
        }
        let cell = (position[0] as usize, position[1] as usize);
        if cell.0 >= geometry.columns {
            continue;
        }
        if occupied.insert(cell) {
            assigned.insert(item.filename.clone(), cell);
        }
    }

    for (filename, position) in stored {
        if !reserved.contains(filename) {
            continue;
        }
        if position[0] < 0 || position[1] < 0 {
            continue;
        }
        let cell = (position[0] as usize, position[1] as usize);
        if cell.0 < geometry.columns {
            occupied.insert(cell);
        }
    }

    let mut index = 0;
    for item in items {
        if assigned.contains_key(&item.filename) {
            continue;
        }
        loop {
            let cell = geometry.cell_for_index(index);
            index += 1;
            if occupied.insert(cell) {
                assigned.insert(item.filename.clone(), cell);
                break;
            }
        }
    }

    let mut fixes = Vec::new();
    for item in items {
        let Some(stored_position) = stored.get(&item.filename) else {
            continue;
        };
        let Some((column, row)) = assigned.get(&item.filename).copied() else {
            continue;
        };
        let position = [column as i32, row as i32];
        if *stored_position != position {
            fixes.push((item.filename.clone(), position));
        }
    }

    (assigned, fixes)
}

fn item_widget(item: &DesktopItem, geometry: &GridGeometry) -> ItemWidget {
    let image = gtk::Image::from_gicon(&item.icon);
    image.set_pixel_size(geometry.icon_size);
    image.set_halign(Align::Center);
    image.set_valign(Align::End);

    let label = gtk::Label::new(Some(&item.name));
    label.add_css_class("desk-label");
    let attributes = pango::AttrList::new();
    attributes.insert(pango::AttrSize::new(geometry.font_size * pango::SCALE));
    label.set_attributes(Some(&attributes));
    label.set_wrap(true);
    label.set_wrap_mode(pango::WrapMode::WordChar);
    label.set_lines(2);
    label.set_ellipsize(pango::EllipsizeMode::End);
    label.set_justify(gtk::Justification::Center);
    label.set_halign(Align::Center);
    label.set_valign(Align::Start);
    label.set_max_width_chars(((geometry.cell_w - 12) / 7).max(4));
    label.set_size_request(geometry.cell_w - 10, geometry.label_height);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.add_css_class("desk-item");
    content.append(&image);
    content.append(&label);
    content.set_size_request(geometry.cell_w, geometry.cell_h);

    ItemWidget {
        root: content,
        image,
        label,
        fingerprint: item_fingerprint(item, geometry),
        is_image: item.is_image,
        thumbnail_applied: Cell::new(false),
    }
}

fn item_fingerprint(item: &DesktopItem, geometry: &GridGeometry) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}",
        item.name,
        item.is_image,
        item.size,
        item.modified_usec,
        geometry.icon_size,
        geometry.font_size
    )
}

fn add_action<F: Fn(&Rc<DesktopView>) + 'static>(
    group: &gio::SimpleActionGroup,
    view: &Rc<DesktopView>,
    name: &str,
    callback: F,
) {
    let weak = Rc::downgrade(view);
    let action = gio::SimpleAction::new(name, None);
    action.connect_activate(move |_, _| {
        if let Some(view) = weak.upgrade() {
            callback(&view);
        }
    });
    group.add_action(&action);
}

fn file_content_provider(files: &[gio::File]) -> gdk::ContentProvider {
    let file_list = gdk::FileList::from_array(files);
    let file_value = file_list.to_value();
    let file_provider = gdk::ContentProvider::for_value(&file_value);
    let mut uris = files
        .iter()
        .map(|file| file.uri().to_string())
        .collect::<Vec<_>>()
        .join("\r\n");
    uris.push_str("\r\n");
    let uri_provider =
        gdk::ContentProvider::for_bytes("text/uri-list", &glib::Bytes::from(uris.as_bytes()));
    gdk::ContentProvider::new_union(&[file_provider, uri_provider])
}

fn drop_action(offered: gdk::DragAction) -> gdk::DragAction {
    let copy = offered.contains(gdk::DragAction::COPY);
    let move_files = offered.contains(gdk::DragAction::MOVE);
    if move_files && !copy {
        return gdk::DragAction::MOVE;
    }
    if copy && !move_files {
        return gdk::DragAction::COPY;
    }
    if current_modifiers().contains(gdk::ModifierType::SHIFT_MASK) {
        gdk::DragAction::MOVE
    } else {
        gdk::DragAction::COPY
    }
}

fn offered_actions(target: &gtk::DropTarget) -> gdk::DragAction {
    target
        .current_drop()
        .map(|drop| drop.actions())
        .unwrap_or(gdk::DragAction::COPY | gdk::DragAction::MOVE)
}

fn ordered_filenames(assignments: &HashMap<String, (usize, usize)>) -> Vec<String> {
    let mut placed: Vec<(&String, &(usize, usize))> = assignments.iter().collect();
    placed.sort_by_key(|(_, (column, row))| (*row, *column));
    placed
        .into_iter()
        .map(|(filename, _)| filename.clone())
        .collect()
}

fn current_modifiers() -> gdk::ModifierType {
    gdk::Display::default()
        .and_then(|display| display.default_seat())
        .and_then(|seat| seat.pointer())
        .map(|pointer| pointer.modifier_state())
        .unwrap_or(gdk::ModifierType::empty())
}

fn stem_range(filename: &str) -> (usize, usize) {
    let path = Path::new(filename);
    match path.file_stem() {
        Some(stem) => {
            let length = stem.to_string_lossy().chars().count();
            (0, length)
        }
        None => (0, filename.chars().count()),
    }
}

fn unique_new_name(dir: &Path, base: &str, extension: Option<&str>) -> String {
    for number in 1.. {
        let name = match (number, extension) {
            (1, Some(extension)) => format!("{base}.{extension}"),
            (1, None) => base.to_string(),
            (number, Some(extension)) => format!("{base} {number}.{extension}"),
            (number, None) => format!("{base} {number}"),
        };
        if !path_exists(&dir.join(&name)) {
            return name;
        }
    }
    unreachable!()
}

fn property_row(container: &gtk::Box, name: &str, value: &str) {
    let name_label = gtk::Label::new(Some(name));
    name_label.add_css_class("dim-label");
    name_label.set_xalign(0.0);
    let value_label = gtk::Label::new(Some(value));
    value_label.set_xalign(0.0);
    value_label.set_wrap(true);
    value_label.set_selectable(true);
    value_label.set_max_width_chars(44);
    container.append(&name_label);
    container.append(&value_label);
}

fn format_size(size: i64) -> String {
    if size < 1024 {
        return format!("{size} B");
    }
    let size = size as f64;
    let units = ["KB", "MB", "GB", "TB"];
    let mut value = size / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < units.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", units[unit])
}

fn format_time(timestamp: i64) -> String {
    if timestamp <= 0 {
        return "-".to_string();
    }
    glib::DateTime::from_unix_local(timestamp)
        .ok()
        .and_then(|date_time| date_time.format("%Y-%m-%d %H:%M").ok())
        .map(|formatted| formatted.to_string())
        .unwrap_or_else(|| "-".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_positions_reuse_the_same_screen_grid() {
        let geometry = GridGeometry::new(1920, 1172, 96, 12, 16);
        assert_eq!(geometry.page_of(0), 0);
        assert_eq!(geometry.page_of(geometry.rows), 1);
        assert_eq!(geometry.page_position(0, geometry.rows, 1), Some((16, 16)));
        assert_eq!(geometry.page_position(0, 0, 1), None);
    }

    #[test]
    fn order_follows_cells_after_a_drop() {
        let mut assignments = HashMap::new();
        assignments.insert("b".to_string(), (0, 1));
        assignments.insert("a".to_string(), (1, 0));
        assignments.insert("c".to_string(), (0, 0));
        assert_eq!(
            ordered_filenames(&assignments),
            vec!["c".to_string(), "a".to_string(), "b".to_string()]
        );
    }
}
