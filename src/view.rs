use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::{Align, gdk, gio, glib, pango};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use crate::model::{DesktopItem, DesktopModel};
use crate::persist::{CleanupAlignment, NameEllipsis, Persistence, Settings, SortMode};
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
const PREVIEW_IMAGE_SIZE: i32 = 1600;
const PREVIEW_DECODE_MAX: i32 = PREVIEW_IMAGE_SIZE;
const PREVIEW_TEXT_MAX_BYTES: u64 = 256 * 1024;
const PREVIEW_TEXT_MAX_LINES: usize = 2000;
const PDF_RENDER_TIMEOUT_SECONDS: u32 = 10;

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn trim_heap() {
    // Preview decodes are large and short-lived. Return freed worker-arena
    // pages to the OS instead of holding them for the rest of the session.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
fn trim_heap() {}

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
    icon_theme: RefCell<gtk::IconTheme>,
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
    menu_submenu: RefCell<Option<gtk::Box>>,
    menu_open: Cell<bool>,
    menu_anchor: Cell<(f64, f64)>,
    pointer: Cell<(f64, f64)>,
    pending_edit: RefCell<Option<(String, Instant)>>,
    deferred_relayout: Cell<bool>,
    relayout_source: RefCell<Option<glib::SourceId>>,
    model_listener: Cell<u64>,
    preview: RefCell<Option<Rc<PreviewWidgets>>>,
    preview_current: RefCell<Option<String>>,
    preview_generation: Cell<u64>,
    preview_pdf_cancel: RefCell<Option<gio::Cancellable>>,
}

#[derive(Clone)]
struct ItemWidget {
    root: gtk::Box,
    image: gtk::Image,
    label: gtk::Label,
    label_slot: gtk::Box,
    label_slot_size: (i32, i32),
    labels_visible: bool,
    full_name: String,
    content_type: String,
    fingerprint: ItemFingerprint,
    is_image: bool,
    selected: Cell<bool>,
    thumbnail_applied: Cell<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ItemFingerprint {
    is_dir: bool,
    is_image: bool,
    size: i64,
    modified: i64,
    modified_usec: i64,
    icon_size: i32,
    font_size: i32,
    cell_w: i32,
    cell_h: i32,
    selection_padding: i32,
    name_max_chars: i32,
    name_ellipsis: NameEllipsis,
    show_labels: bool,
    scale: i32,
}

struct Editing {
    filename: String,
    root: gtk::Box,
    label_slot: gtk::Box,
    label_slot_size: (i32, i32),
    image: gtk::Image,
    label: gtk::Label,
    labels_visible: bool,
    editor: gtk::TextView,
    edit_box: gtk::Overlay,
    error: gtk::Label,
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

struct PreviewWidgets {
    window: gtk::Window,
    title: gtk::Label,
    meta: gtk::Label,
    icon: gtk::Image,
    stack: gtk::Stack,
    picture: gtk::Picture,
    text_view: gtk::TextView,
    fallback_icon: gtk::Image,
    fallback_label: gtk::Label,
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
    selection_padding: i32,
    name_max_chars: i32,
    name_ellipsis: NameEllipsis,
    show_labels: bool,
    scale: i32,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuPage {
    Sort,
    IconSize,
    CleanupDirection,
    Properties,
    OpenWith,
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
            icon_theme: RefCell::new(make_icon_theme()),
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
            menu_submenu: RefCell::new(None),
            menu_open: Cell::new(false),
            menu_anchor: Cell::new((0.0, 0.0)),
            pointer: Cell::new((100.0, 100.0)),
            pending_edit: RefCell::new(None),
            deferred_relayout: Cell::new(false),
            relayout_source: RefCell::new(None),
            model_listener: Cell::new(0),
            preview: RefCell::new(None),
            preview_current: RefCell::new(None),
            preview_generation: Cell::new(0),
            preview_pdf_cancel: RefCell::new(None),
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
                view.schedule_relayout();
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

    pub fn refresh_icon_theme(&self) {
        let Some(geometry) = *self.geometry.borrow() else {
            return;
        };
        *self.icon_theme.borrow_mut() = make_icon_theme();
        let theme = self.icon_theme.borrow().clone();
        for (filename, widget) in self.widgets.borrow().iter() {
            if widget.thumbnail_applied.get() {
                continue;
            }
            let Some(item) = self.model.item(filename) else {
                continue;
            };
            apply_icon_image(
                &widget.image,
                &item.icon,
                geometry.icon_size,
                geometry.scale,
                &theme,
            );
        }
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
            &self.relayout_source,
        ] {
            if let Some(source) = source.borrow_mut().take() {
                source.remove();
            }
        }
        self.menu_open.set(false);
        self.menu_panel.borrow_mut().take();
        self.menu_submenu.borrow_mut().take();
        if let Some(window) = self.menu_window.borrow_mut().take() {
            window.destroy();
        }
        if let Some(window) = self.toast_window.borrow_mut().take() {
            window.destroy();
        }
        self.cancel_pdf_render();
        if let Some(preview) = self.preview.borrow_mut().take() {
            preview.window.destroy();
        }
        self.preview_current.borrow_mut().take();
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
        self.show_secondary_menu(x, y);
    }

    fn show_secondary_menu(self: &Rc<Self>, x: f64, y: f64) {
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
            gdk::Key::space => {
                self.show_preview();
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

    fn schedule_relayout(&self) {
        if self.relayout_source.borrow().is_some() {
            return;
        }
        let weak = self.this.borrow().clone();
        let id = glib::idle_add_local_once(move || {
            if let Some(view) = weak.upgrade() {
                *view.relayout_source.borrow_mut() = None;
                view.relayout();
            }
        });
        *self.relayout_source.borrow_mut() = Some(id);
    }

    fn relayout(&self) {
        if let Some(source) = self.relayout_source.borrow_mut().take() {
            source.remove();
        }
        let (width, height) = self.size.get();
        if width <= 0 || height <= 0 {
            return;
        }
        if self.editing.borrow().is_some() {
            self.deferred_relayout.set(true);
            return;
        }
        self.clear_hover();
        self.clear_folder_drop();

        let (
            items,
            icon_size,
            label_font_size,
            grid_padding,
            selection_padding,
            name_max_chars,
            name_ellipsis,
            cleanup_alignment,
            label_min_icon_size,
            hide_labels,
            stored,
        ) = {
            let settings = self.settings.borrow();
            (
                self.model
                    .visible_items(settings.show_hidden, settings.sort),
                settings.icon_size,
                settings.label_font_size,
                settings.grid_padding,
                settings.selection_padding,
                settings.name_max_chars,
                settings.name_ellipsis,
                settings.cleanup_alignment,
                settings.label_min_icon_size,
                settings.hide_labels,
                settings
                    .positions
                    .get(&self.monitor_name)
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        let stored = self.prune_reserved_slots(stored);
        let reserved_slots = self.reserved_slots.borrow();
        let reserved: HashSet<&str> = reserved_slots.keys().map(String::as_str).collect();

        self.prune_selection(&items);
        let previous_geometry = *self.geometry.borrow();
        let mut geometry =
            GridGeometry::new(width, height, icon_size, label_font_size, grid_padding);
        let max_padding_x = ((geometry.cell_w - icon_size) / 2).max(0);
        let max_padding_y = ((geometry.cell_h - icon_size - 6 - geometry.label_height) / 2).max(0);
        geometry.selection_padding = selection_padding.min(max_padding_x).min(max_padding_y);
        geometry.name_max_chars = name_max_chars;
        geometry.name_ellipsis = name_ellipsis;
        geometry.show_labels = !hide_labels && icon_size >= label_min_icon_size;
        geometry.scale = self.monitor.scale_factor().max(1);
        if !geometry.show_labels {
            geometry.set_labels_hidden(height, grid_padding);
        }
        let layout_metrics_changed = previous_geometry.is_some_and(|previous| {
            previous.cell_w != geometry.cell_w
                || previous.cell_h != geometry.cell_h
                || previous.padding != geometry.padding
        });
        let (assignments, fixes) = compute_assignments(
            &items,
            &geometry,
            &stored,
            &reserved,
            cleanup_alignment,
            previous_geometry.as_ref(),
            layout_metrics_changed,
        );

        *self.geometry.borrow_mut() = Some(geometry);
        *self.cell_map.borrow_mut() = assignments
            .iter()
            .map(|(filename, cell)| (*cell, filename.clone()))
            .collect();
        // Display-only corrections are enough when only the viewport changes.
        // When cell/layout metrics change, persist the moved cells so an icon
        // that no longer fits the first page cannot disappear on the next
        // relayout.
        if layout_metrics_changed && !fixes.is_empty() {
            let positions = {
                let mut settings = self.settings.borrow_mut();
                let map = settings
                    .positions
                    .entry(self.monitor_name.clone())
                    .or_default();
                for (filename, position) in &fixes {
                    map.insert(filename.clone(), *position);
                }
                settings.positions.clone()
            };
            self.persistence.save_layout_debounced(&positions);
        }

        let mut placed: Vec<(&DesktopItem, (usize, usize))> = items
            .iter()
            .filter_map(|item| assignments.get(&item.filename).map(|cell| (item, *cell)))
            .collect();
        let icon_theme = self.icon_theme.borrow().clone();
        let label_attributes = label_attributes(label_font_size);
        placed.sort_by_key(|(_, cell)| *cell);
        let max_row = placed.iter().map(|(_, cell)| cell.1).max().unwrap_or(0);
        let pages = (max_row / geometry.rows + 1).max(1);
        let page = self.page.get().min(pages - 1);
        self.page.set(page);
        *self.order.borrow_mut() = placed
            .iter()
            .map(|(item, _)| item.filename.clone())
            .collect();
        *self.assignments.borrow_mut() = assignments;

        let selection = self.selection.borrow();
        let page_names: HashSet<&str> = placed
            .iter()
            .filter(|(_, (_, row))| geometry.page_of(*row) == page)
            .map(|(item, _)| item.filename.as_str())
            .collect();
        let stale: Vec<String> = self
            .widgets
            .borrow()
            .keys()
            .filter(|name| !page_names.contains(name.as_str()))
            .cloned()
            .collect();
        drop(page_names);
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
                Some(widget)
                    if widget.full_name == item.name
                        && widget.content_type == item.content_type
                        && widget.fingerprint == fingerprint =>
                {
                    (widget, false)
                }
                Some(widget) => {
                    self.fixed.remove(&widget.root);
                    (
                        item_widget(item, &geometry, &icon_theme, &label_attributes),
                        true,
                    )
                }
                None => (
                    item_widget(item, &geometry, &icon_theme, &label_attributes),
                    true,
                ),
            };
            let selected = selection.iter().any(|name| name == &item.filename);
            if widget.selected.get() != selected {
                if selected {
                    widget.root.add_css_class("selected");
                } else {
                    widget.root.remove_css_class("selected");
                }
                widget.selected.set(selected);
            }
            let needs_thumbnail = item.is_image && !widget.thumbnail_applied.get();
            if is_new {
                self.fixed.put(&widget.root, x as f64, y as f64);
                self.attach_drag_source(item, &widget.root);
            } else {
                self.fixed.move_(&widget.root, x as f64, y as f64);
            }
            self.widgets
                .borrow_mut()
                .insert(item.filename.clone(), widget);
            if needs_thumbnail {
                self.request_thumbnail(item, geometry.icon_size);
            }
        }
        drop(selection);
        drop(reserved_slots);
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
            self.thumb_retry_attempts.set(0);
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
        let preview_missing = self
            .preview_current
            .borrow()
            .as_ref()
            .is_some_and(|filename| self.model.item(filename).is_none());
        if preview_missing {
            self.close_preview();
        }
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
            let selected = selection.iter().any(|name| name == filename);
            if widget.selected.get() == selected {
                continue;
            }
            if selected {
                widget.root.add_css_class("selected");
            } else {
                widget.root.remove_css_class("selected");
            }
            widget.selected.set(selected);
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
    ) -> HashMap<String, [i32; 2]> {
        let mut expired = Vec::new();
        {
            let mut reserved = self.reserved_slots.borrow_mut();
            reserved.retain(|name, started| {
                if self.model.contains(name) || !stored.contains_key(name) {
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
                if !self.model.contains(name) && !reserved.contains_key(name) {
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
            decode_max: 512,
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
            decode_max: 512,
            cache: true,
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
        let widgets = self.widgets.borrow();
        if let Some(widget) = widgets.get(&key.filename) {
            widget.thumbnail_applied.set(true);
            widget.image.set_paintable(Some(texture));
            widget.image.set_pixel_size(key.size);
        }
    }

    fn request_missing_thumbnails(&self) {
        let Some(geometry) = *self.geometry.borrow() else {
            return;
        };
        let names: Vec<String> = self
            .widgets
            .borrow()
            .iter()
            .filter(|(_, widget)| widget.is_image && !widget.thumbnail_applied.get())
            .map(|(name, _)| name.clone())
            .collect();
        for name in names {
            if let Some(item) = self.model.item(&name) {
                self.request_thumbnail(&item, geometry.icon_size);
            }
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
                view.request_missing_thumbnails();
                view.schedule_thumbnail_retry();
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
        let conflicts = {
            let cell_map = self.cell_map.borrow();
            targets.iter().any(|(_, target)| {
                cell_map
                    .get(target)
                    .is_some_and(|name| !selected.contains(name.as_str()))
            })
        };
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
        if self.panel_open() || self.editing.borrow().is_some() {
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
            .map(|widget| {
                !widget.label.is_visible()
                    || widget.label.layout().is_ellipsized()
                    || widget.label.text().as_str() != widget.full_name
                    || widget.full_name.chars().count()
                        > (widget.label.max_width_chars().max(1) as usize) * 2
            })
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
            .edit_box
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
        let Some((root, label_slot, label_slot_size, image, label, labels_visible)) =
            self.widgets.borrow().get(filename).map(|widget| {
                (
                    widget.root.clone(),
                    widget.label_slot.clone(),
                    widget.label_slot_size,
                    widget.image.clone(),
                    widget.label.clone(),
                    widget.labels_visible,
                )
            })
        else {
            return;
        };
        let Some(geometry) = *self.geometry.borrow() else {
            return;
        };

        let editor_width = rename_editor_width(&geometry);
        let editor_height = rename_editor_height(&geometry, labels_visible);
        let editor = gtk::TextView::new();
        editor.set_wrap_mode(gtk::WrapMode::WordChar);
        editor.set_accepts_tab(false);
        editor.set_justification(gtk::Justification::Center);
        editor.set_left_margin(4);
        editor.set_right_margin(4);
        editor.set_top_margin(0);
        editor.set_bottom_margin(0);
        editor.set_size_request(editor_width, editor_height);
        editor.set_hexpand(true);
        editor.set_vexpand(true);
        editor.add_css_class("desk-rename-entry");
        let buffer = editor.buffer();
        buffer.set_text(&item.filename);
        let (start, end) = stem_range(&item.filename);
        buffer.select_range(
            &buffer.iter_at_offset(start as i32),
            &buffer.iter_at_offset(end as i32),
        );
        let weak = Rc::downgrade(self);
        buffer.connect_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.clear_rename_error();
                view.update_rename_margins();
            }
        });

        let scrolled = gtk::ScrolledWindow::new();
        scrolled.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Automatic);
        scrolled.set_size_request(editor_width, editor_height);
        scrolled.set_halign(Align::Fill);
        scrolled.set_valign(Align::Fill);
        scrolled.set_vexpand(true);
        scrolled.add_css_class("desk-rename-scroll");
        scrolled.set_child(Some(&editor));

        let error = gtk::Label::new(None);
        error.add_css_class("desk-rename-error");
        error.set_wrap(true);
        error.set_wrap_mode(pango::WrapMode::WordChar);
        error.set_justify(gtk::Justification::Center);
        error.set_xalign(0.5);
        error.set_yalign(0.5);
        error.set_lines(1);
        error.set_ellipsize(pango::EllipsizeMode::End);
        error.set_max_width_chars(((editor_width - 12) / 7).max(8));
        error.set_visible(false);
        error.set_halign(Align::Fill);
        error.set_valign(Align::Fill);
        error.set_margin_start(6);
        error.set_margin_end(6);
        error.set_margin_top(2);
        error.set_margin_bottom(2);

        let edit_box = gtk::Overlay::new();
        edit_box.add_css_class("desk-rename-surface");
        edit_box.set_child(Some(&scrolled));
        edit_box.add_overlay(&error);
        edit_box.set_overflow(gtk::Overflow::Hidden);
        edit_box.set_size_request(editor_width, editor_height);
        edit_box.set_halign(Align::Center);
        edit_box.set_valign(Align::Start);

        let weak = Rc::downgrade(self);
        let click = gtk::GestureClick::new();
        click.connect_pressed(move |_, _, _, _| {
            if let Some(view) = weak.upgrade() {
                view.clear_rename_error();
                if let Some(editing) = view.editing.borrow().as_ref() {
                    editing.editor.grab_focus();
                }
            }
        });
        error.add_controller(click);

        root.add_css_class("renaming");
        label.set_visible(false);
        if !labels_visible {
            image.set_visible(false);
        }
        label_slot.set_visible(true);
        label_slot.set_size_request(editor_width, editor_height);
        label_slot.append(&edit_box);

        *self.editing.borrow_mut() = Some(Editing {
            filename: item.filename.clone(),
            root,
            label_slot,
            label_slot_size,
            image,
            label,
            labels_visible,
            editor: editor.clone(),
            edit_box,
            error,
        });
        self.update_rename_margins();

        let weak = Rc::downgrade(self);
        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        keys.connect_key_pressed(move |_, key, _, _| {
            let Some(view) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            if key == gdk::Key::Return || key == gdk::Key::KP_Enter {
                view.finish_rename(true);
                glib::Propagation::Stop
            } else if key == gdk::Key::Escape {
                view.cancel_rename();
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
        editor.add_controller(keys);

        let weak = Rc::downgrade(self);
        let focus = gtk::EventControllerFocus::new();
        focus.connect_leave(move |_| {
            if let Some(view) = weak.upgrade() {
                view.finish_rename(true);
            }
        });
        editor.add_controller(focus);

        editor.grab_focus();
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
            let buffer = editing.editor.buffer();
            (
                editing.filename.clone(),
                buffer
                    .text(&buffer.start_iter(), &buffer.end_iter(), false)
                    .to_string(),
            )
        };

        if !valid_new_name(&new_name) {
            self.rename_error("Invalid name");
            return;
        }
        if new_name == filename {
            self.cancel_rename();
            return;
        }
        let target = self.model.dir().join(&new_name);
        if path_exists(&target) {
            self.rename_error("Name exists");
            return;
        }

        let editing = self.editing.borrow_mut().take();
        let Some(editing) = editing else {
            return;
        };
        self.root.grab_focus();
        editing.root.remove_css_class("renaming");
        editing.label_slot.remove(&editing.edit_box);
        editing
            .label_slot
            .set_size_request(editing.label_slot_size.0, editing.label_slot_size.1);
        editing.label_slot.set_visible(editing.labels_visible);
        editing.image.set_visible(true);
        editing.label.set_visible(editing.labels_visible);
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

    fn update_rename_margins(&self) {
        let Some(geometry) = *self.geometry.borrow() else {
            return;
        };
        let editing = self.editing.borrow();
        let Some(editing) = editing.as_ref() else {
            return;
        };
        let width = rename_editor_width(&geometry);
        let height = rename_editor_height(&geometry, editing.labels_visible);
        let buffer = editing.editor.buffer();
        let text = buffer.text(&buffer.start_iter(), &buffer.end_iter(), false);
        let layout = editing.editor.create_pango_layout(Some(&text));
        layout.set_width((width - 8).max(16) * pango::SCALE);
        layout.set_wrap(pango::WrapMode::WordChar);
        let attributes = pango::AttrList::new();
        attributes.insert(pango::AttrSize::new(geometry.font_size * pango::SCALE));
        layout.set_attributes(Some(&attributes));
        let (_, text_height) = layout.pixel_size();
        let margin = if layout.line_count() <= 1 {
            ((height - text_height) / 2).max(0)
        } else {
            0
        };
        editing.editor.set_top_margin(margin);
        editing.editor.set_bottom_margin(0);
    }

    fn clear_rename_error(&self) {
        let editing = self.editing.borrow();
        let Some(editing) = editing.as_ref() else {
            return;
        };
        if !editing.error.is_visible() {
            return;
        }
        editing.error.set_visible(false);
        editing.editor.set_opacity(1.0);
        editing.editor.set_cursor_visible(true);
        editing.edit_box.remove_css_class("error");
    }

    fn rename_error(&self, message: &str) {
        let editing = self.editing.borrow();
        let Some(editing) = editing.as_ref() else {
            return;
        };
        editing.error.set_text(message);
        editing.error.set_visible(true);
        editing.editor.set_opacity(0.0);
        editing.editor.set_cursor_visible(false);
        editing.edit_box.add_css_class("error");
        editing.editor.grab_focus();
    }

    fn cancel_rename(&self) {
        let editing = self.editing.borrow_mut().take();
        self.root.grab_focus();
        if let Some(editing) = editing {
            editing.root.remove_css_class("renaming");
            editing.label_slot.remove(&editing.edit_box);
            editing
                .label_slot
                .set_size_request(editing.label_slot_size.0, editing.label_slot_size.1);
            editing.label_slot.set_visible(editing.labels_visible);
            editing.image.set_visible(true);
            editing.label.set_visible(editing.labels_visible);
        }
        self.flush_deferred_relayout();
    }

    fn show_menu_wait(&self, text: &str) {
        self.close_submenu();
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
            self.close_panel();
            self.select_only(&filename);
            self.anchor.replace(Some(filename.clone()));
            self.start_rename(&filename);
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

    fn toggle_labels(&self) {
        let hidden = self.settings.borrow().hide_labels;
        if let Some(host) = self.host.upgrade() {
            host.set_hide_labels(!hidden);
            return;
        }
        let config = {
            let mut settings = self.settings.borrow_mut();
            settings.hide_labels = !settings.hide_labels;
            settings.config()
        };
        self.persistence.save_config_debounced(&config);
        self.refresh();
    }

    fn set_cleanup_alignment(&self, alignment: CleanupAlignment) {
        if let Some(host) = self.host.upgrade() {
            host.set_cleanup_alignment(alignment);
            return;
        }
        let config = {
            let mut settings = self.settings.borrow_mut();
            settings.cleanup_alignment = alignment;
            settings.config()
        };
        self.persistence.save_config_debounced(&config);
        self.clean_up();
    }

    fn selected_items(&self) -> Vec<DesktopItem> {
        self.model
            .items_by_filenames(&self.selection.borrow().clone())
    }

    fn show_preview(self: &Rc<Self>) {
        if self.preview_current.borrow().is_some() {
            self.close_preview();
            return;
        }
        let Some(filename) = self.selection.borrow().first().cloned() else {
            return;
        };
        self.show_preview_for(&filename);
    }

    fn ensure_preview(self: &Rc<Self>) -> Rc<PreviewWidgets> {
        if let Some(existing) = self.preview.borrow().as_ref().cloned() {
            return existing;
        }

        let window = gtk::Window::new();
        window.add_css_class("desk-preview-window");
        window.set_decorated(false);
        window.set_default_size(900, 700);
        window.init_layer_shell();
        window.set_layer(Layer::Overlay);
        window.set_namespace(Some("hypr-desk-preview"));
        window.set_monitor(Some(&self.monitor));
        window.set_keyboard_mode(KeyboardMode::Exclusive);
        window.set_exclusive_zone(0);
        for edge in [Edge::Top, Edge::Bottom, Edge::Left, Edge::Right] {
            window.set_anchor(edge, true);
        }

        let overlay = gtk::Overlay::new();
        let scrim = gtk::Box::new(gtk::Orientation::Vertical, 0);
        scrim.add_css_class("desk-preview-scrim");
        scrim.set_hexpand(true);
        scrim.set_vexpand(true);
        let scrim_click = gtk::GestureClick::new();
        scrim_click.set_button(1);
        let weak = Rc::downgrade(self);
        scrim_click.connect_released(move |_, _, _, _| {
            if let Some(view) = weak.upgrade() {
                view.close_preview();
            }
        });
        scrim.add_controller(scrim_click);
        overlay.set_child(Some(&scrim));

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 10);
        panel.add_css_class("desk-preview");
        panel.set_halign(Align::Center);
        panel.set_valign(Align::Center);
        let monitor_geometry = self.monitor.geometry();
        let panel_width = (monitor_geometry.width() * 4 / 5).clamp(520, 1100);
        let panel_height = (monitor_geometry.height() * 4 / 5).clamp(360, 820);
        panel.set_size_request(panel_width, panel_height);

        let header = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        header.add_css_class("desk-preview-header");
        let icon = gtk::Image::new();
        icon.set_pixel_size(32);
        icon.set_valign(Align::Center);

        let title = gtk::Label::new(None);
        title.add_css_class("desk-preview-title");
        title.set_xalign(0.0);
        title.set_ellipsize(pango::EllipsizeMode::End);
        title.set_max_width_chars(64);
        let meta = gtk::Label::new(None);
        meta.add_css_class("desk-preview-meta");
        meta.set_xalign(0.0);
        meta.set_ellipsize(pango::EllipsizeMode::End);

        let title_box = gtk::Box::new(gtk::Orientation::Vertical, 2);
        title_box.set_hexpand(true);
        title_box.append(&title);
        title_box.append(&meta);

        let close = gtk::Button::with_label("Close");
        close.add_css_class("desk-preview-button");
        close.set_valign(Align::Center);

        header.append(&icon);
        header.append(&title_box);
        header.append(&close);

        let stage = gtk::Box::new(gtk::Orientation::Vertical, 0);
        stage.add_css_class("desk-preview-stage");
        stage.set_hexpand(true);
        stage.set_vexpand(true);

        let stack = gtk::Stack::new();
        stack.set_hexpand(true);
        stack.set_vexpand(true);

        let picture = gtk::Picture::new();
        picture.set_content_fit(gtk::ContentFit::Contain);
        picture.set_can_shrink(true);
        picture.set_hexpand(true);
        picture.set_vexpand(true);
        stack.add_named(&picture, Some("image"));

        let text_view = gtk::TextView::new();
        text_view.set_editable(false);
        text_view.set_cursor_visible(false);
        text_view.set_monospace(true);
        text_view.set_wrap_mode(gtk::WrapMode::WordChar);
        text_view.set_left_margin(12);
        text_view.set_right_margin(12);
        text_view.set_top_margin(10);
        text_view.set_bottom_margin(10);
        text_view.add_css_class("desk-preview-text");
        let text_scroll = gtk::ScrolledWindow::new();
        text_scroll.set_policy(gtk::PolicyType::Automatic, gtk::PolicyType::Automatic);
        text_scroll.set_hexpand(true);
        text_scroll.set_vexpand(true);
        text_scroll.set_child(Some(&text_view));
        stack.add_named(&text_scroll, Some("text"));

        let fallback = gtk::Box::new(gtk::Orientation::Vertical, 12);
        fallback.set_halign(Align::Center);
        fallback.set_valign(Align::Center);
        fallback.set_hexpand(true);
        fallback.set_vexpand(true);
        let fallback_icon = gtk::Image::new();
        fallback_icon.set_pixel_size(72);
        let fallback_label = gtk::Label::new(None);
        fallback_label.add_css_class("desk-preview-fallback");
        fallback_label.set_wrap(true);
        fallback_label.set_justify(gtk::Justification::Center);
        fallback_label.set_max_width_chars(48);
        fallback_label.set_xalign(0.5);
        fallback.append(&fallback_icon);
        fallback.append(&fallback_label);
        stack.add_named(&fallback, Some("fallback"));

        stage.append(&stack);

        let footer = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        footer.set_hexpand(true);
        let hint = gtk::Label::new(Some("← → browse · ↑ ↓ row · Space or Esc close"));
        hint.add_css_class("desk-preview-hint");
        hint.set_xalign(0.0);
        hint.set_hexpand(true);
        hint.set_ellipsize(pango::EllipsizeMode::End);
        let open_button = gtk::Button::with_label("Open");
        open_button.add_css_class("desk-preview-button");
        footer.append(&hint);
        footer.append(&open_button);

        panel.append(&header);
        panel.append(&stage);
        panel.append(&footer);
        overlay.add_overlay(&panel);
        window.set_child(Some(&overlay));

        let weak = Rc::downgrade(self);
        close.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.close_preview();
            }
        });

        let weak = Rc::downgrade(self);
        open_button.connect_clicked(move |_| {
            if let Some(view) = weak.upgrade() {
                view.open_previewed();
            }
        });

        let keys = gtk::EventControllerKey::new();
        keys.set_propagation_phase(gtk::PropagationPhase::Capture);
        let weak = Rc::downgrade(self);
        keys.connect_key_pressed(move |_, key, _, modifiers| {
            let Some(view) = weak.upgrade() else {
                return glib::Propagation::Proceed;
            };
            let control = modifiers.contains(gdk::ModifierType::CONTROL_MASK);
            if control {
                return glib::Propagation::Proceed;
            }
            match key {
                gdk::Key::space | gdk::Key::Escape => {
                    view.close_preview();
                    glib::Propagation::Stop
                }
                gdk::Key::Left => {
                    view.move_preview(-1);
                    glib::Propagation::Stop
                }
                gdk::Key::Right => {
                    view.move_preview(1);
                    glib::Propagation::Stop
                }
                gdk::Key::Up => {
                    view.move_preview_row(-1);
                    glib::Propagation::Stop
                }
                gdk::Key::Down => {
                    view.move_preview_row(1);
                    glib::Propagation::Stop
                }
                gdk::Key::Return | gdk::Key::KP_Enter => {
                    view.open_previewed();
                    glib::Propagation::Stop
                }
                _ => glib::Propagation::Proceed,
            }
        });
        window.add_controller(keys);

        let widgets = Rc::new(PreviewWidgets {
            window,
            title,
            meta,
            icon,
            stack,
            picture,
            text_view,
            fallback_icon,
            fallback_label,
        });
        *self.preview.borrow_mut() = Some(Rc::clone(&widgets));
        widgets
    }

    fn show_preview_for(self: &Rc<Self>, filename: &str) {
        let Some(item) = self.model.item(filename) else {
            self.close_preview();
            return;
        };

        self.cancel_pdf_render();
        let preview = self.ensure_preview();
        let generation = self.preview_generation.get().wrapping_add(1);
        self.preview_generation.set(generation);
        *self.preview_current.borrow_mut() = Some(filename.to_string());

        preview.title.set_text(&item.name);
        preview.meta.set_text(&preview_metadata(&item));
        let scale = self.monitor.scale_factor();
        {
            let theme = self.icon_theme.borrow();
            apply_icon_image(&preview.icon, &item.icon, 32, scale, &theme);
            apply_icon_image(&preview.fallback_icon, &item.icon, 64, scale, &theme);
        }
        preview.fallback_label.set_text("Loading preview…");
        preview.stack.set_visible_child_name("fallback");
        preview.window.present();
        preview.window.grab_focus();

        if item.is_dir {
            preview.fallback_label.set_text("Folder");
            return;
        }

        if is_pdf_preview(&item) {
            self.load_preview_pdf(&item, generation);
        } else if is_text_preview(&item) {
            self.load_preview_text(&item, generation);
        } else if item.is_image || (item.thumbnail_valid && item.thumbnail_path.is_some()) {
            self.load_preview_image(&item, generation);
        } else {
            preview.fallback_label.set_text("No preview available");
        }
    }

    fn load_preview_text(self: &Rc<Self>, item: &DesktopItem, generation: u64) {
        let Some(path) = item.file.path() else {
            self.show_preview_message("No text preview");
            return;
        };
        let metadata = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                self.show_preview_message("No text preview");
                return;
            }
        };
        if !metadata.file_type().is_file() || metadata.len() > PREVIEW_TEXT_MAX_BYTES {
            self.show_preview_message("No text preview");
            return;
        }

        let weak = Rc::downgrade(self);
        item.file
            .load_contents_async(None::<&gio::Cancellable>, move |result| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                if view.preview_generation.get() != generation {
                    return;
                }
                let Ok((data, _etag)) = result else {
                    view.show_preview_message("No text preview");
                    return;
                };
                let Ok(text) = String::from_utf8(data.to_vec()) else {
                    view.show_preview_message("No text preview");
                    return;
                };
                view.show_preview_text(&text);
            });
    }

    fn load_preview_pdf(self: &Rc<Self>, item: &DesktopItem, generation: u64) {
        let Some(source) = item.file.path() else {
            self.pdf_preview_failed(&item.filename, generation);
            return;
        };
        let Some(pdftocairo) = glib::find_program_in_path("pdftocairo") else {
            self.pdf_preview_failed(&item.filename, generation);
            return;
        };

        let scale = PREVIEW_IMAGE_SIZE.to_string();
        let argv = [
            pdftocairo.as_os_str(),
            std::ffi::OsStr::new("-png"),
            std::ffi::OsStr::new("-f"),
            std::ffi::OsStr::new("1"),
            std::ffi::OsStr::new("-l"),
            std::ffi::OsStr::new("1"),
            std::ffi::OsStr::new("-singlefile"),
            std::ffi::OsStr::new("-scale-to"),
            std::ffi::OsStr::new(&scale),
            source.as_os_str(),
            std::ffi::OsStr::new("-"),
        ];
        let flags = gio::SubprocessFlags::STDOUT_PIPE | gio::SubprocessFlags::STDERR_SILENCE;
        let subprocess = match gio::Subprocess::newv(&argv, flags) {
            Ok(subprocess) => subprocess,
            Err(_) => {
                self.pdf_preview_failed(&item.filename, generation);
                return;
            }
        };

        self.show_preview_message("Rendering PDF…");
        let cancellable = gio::Cancellable::new();
        *self.preview_pdf_cancel.borrow_mut() = Some(cancellable.clone());
        let cancel = cancellable.clone();
        glib::timeout_add_seconds_local_once(PDF_RENDER_TIMEOUT_SECONDS, move || {
            cancel.cancel();
        });

        let filename = item.filename.clone();
        let done = subprocess.clone();
        let weak = Rc::downgrade(self);
        subprocess.communicate_async(None, Some(&cancellable), move |result| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            if view.preview_generation.get() != generation
                || view.preview_current.borrow().as_deref() != Some(filename.as_str())
            {
                return;
            }
            let texture = if done.is_successful() {
                result
                    .ok()
                    .and_then(|(stdout, _stderr)| stdout)
                    .and_then(|bytes| gdk::Texture::from_bytes(&bytes).ok())
            } else {
                None
            };
            if let Some(texture) = texture {
                if let Some(preview) = view.preview.borrow().as_ref() {
                    preview.picture.set_paintable(Some(&texture));
                    preview.stack.set_visible_child_name("image");
                }
            } else {
                view.pdf_preview_failed(&filename, generation);
            }
        });
    }

    fn pdf_preview_failed(self: &Rc<Self>, filename: &str, generation: u64) {
        if self.preview_generation.get() != generation
            || self.preview_current.borrow().as_deref() != Some(filename)
        {
            return;
        }
        let Some(item) = self.model.item(filename) else {
            self.close_preview();
            return;
        };
        if item.thumbnail_valid && item.thumbnail_path.is_some() {
            self.load_preview_image(&item, generation);
        } else {
            self.show_preview_message("No PDF preview");
        }
    }

    fn load_preview_image(self: &Rc<Self>, item: &DesktopItem, generation: u64) {
        let Some(source) = item.file.path() else {
            self.show_preview_message("No preview available");
            return;
        };
        let key = ThumbKey {
            filename: item.filename.clone(),
            size: PREVIEW_IMAGE_SIZE,
            decode_max: PREVIEW_DECODE_MAX,
            modified: item.modified,
            modified_usec: item.modified_usec,
            file_size: item.size,
        };
        let job = ThumbJob {
            key: key.clone(),
            source,
            thumbnail: if item.is_image {
                None
            } else {
                item.thumbnail_path.clone()
            },
            thumbnail_valid: item.thumbnail_valid && !item.is_image,
            decode_max: PREVIEW_DECODE_MAX,
            cache: false,
        };

        let weak = Rc::downgrade(self);
        let callback: ThumbCallback = Rc::new(move |key, texture| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            if view.preview_generation.get() != generation {
                return;
            }
            if view.preview_current.borrow().as_deref() != Some(key.filename.as_str()) {
                return;
            }
            if let Some(preview) = view.preview.borrow().as_ref() {
                preview.picture.set_paintable(Some(texture));
                preview.stack.set_visible_child_name("image");
            }
        });
        self.thumbnails.request(job, callback);

        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(Duration::from_secs(4), move || {
            let Some(view) = weak.upgrade() else {
                return;
            };
            if view.preview_generation.get() != generation {
                return;
            }
            if let Some(preview) = view.preview.borrow().as_ref()
                && preview.stack.visible_child_name().as_deref() == Some("fallback")
            {
                preview.fallback_label.set_text("No preview available");
            }
        });
    }

    fn show_preview_text(self: &Rc<Self>, text: &str) {
        let Some(preview) = self.preview.borrow().as_ref().cloned() else {
            return;
        };
        preview
            .text_view
            .buffer()
            .set_text(&preview_text_content(text));
        preview.stack.set_visible_child_name("text");
        preview.text_view.grab_focus();
    }

    fn show_preview_message(self: &Rc<Self>, message: &str) {
        if let Some(preview) = self.preview.borrow().as_ref() {
            preview.fallback_label.set_text(message);
            preview.stack.set_visible_child_name("fallback");
        }
    }

    fn cancel_pdf_render(&self) {
        if let Some(cancellable) = self.preview_pdf_cancel.borrow_mut().take() {
            cancellable.cancel();
        }
    }

    fn hide_preview(&self) {
        self.cancel_pdf_render();
        self.preview_generation
            .set(self.preview_generation.get().wrapping_add(1));
        self.preview_current.borrow_mut().take();
        if let Some(preview) = self.preview.borrow_mut().take() {
            preview.window.set_visible(false);
            preview.picture.set_paintable(None::<&gdk::Paintable>);
            preview.text_view.buffer().set_text("");
            preview.fallback_label.set_text("");
            let window = preview.window.clone();
            glib::idle_add_local_once(move || {
                window.destroy();
                glib::timeout_add_local_once(Duration::from_millis(100), trim_heap);
            });
        }
    }

    fn close_preview(&self) {
        if self.preview_current.borrow().is_none() {
            return;
        }
        self.hide_preview();
        let weak = self.this.borrow().clone();
        glib::idle_add_local_once(move || {
            if let Some(view) = weak.upgrade()
                && view.preview_current.borrow().is_none()
            {
                view.focus_desktop();
            }
        });
    }

    fn move_preview(self: &Rc<Self>, delta: i32) {
        let Some(current) = self.preview_current.borrow().clone() else {
            return;
        };
        let page = self.page.get();
        let rows = self
            .geometry
            .borrow()
            .as_ref()
            .map(|geometry| geometry.rows)
            .unwrap_or(1)
            .max(1);
        let assignments = self.assignments.borrow();
        let order: Vec<String> = self
            .order
            .borrow()
            .iter()
            .filter(|filename| {
                assignments
                    .get(*filename)
                    .is_some_and(|(_, row)| row / rows == page)
            })
            .cloned()
            .collect();
        drop(assignments);
        let Some(position) = order.iter().position(|filename| filename == &current) else {
            return;
        };
        if order.is_empty() {
            return;
        }
        let next = (position as i32 + delta).clamp(0, order.len() as i32 - 1) as usize;
        if next == position {
            return;
        }
        let filename = order[next].clone();
        self.focus_previewed(&filename);
    }

    fn move_preview_row(self: &Rc<Self>, delta: i32) {
        let Some(current) = self.preview_current.borrow().clone() else {
            return;
        };
        let Some((column, row)) = self.assignments.borrow().get(&current).copied() else {
            return;
        };
        let rows = self
            .geometry
            .borrow()
            .as_ref()
            .map(|geometry| geometry.rows)
            .unwrap_or(1)
            .max(1);
        let page = self.page.get();
        if row / rows != page {
            return;
        }
        let page_start = page * rows;
        let page_end = page_start + rows;
        for step in 1..=rows as i32 {
            let target = row as i32 + delta * step;
            if target < page_start as i32 || target as usize >= page_end {
                break;
            }
            if let Some(filename) = self.filename_at_cell(column, target as usize) {
                self.focus_previewed(&filename);
                return;
            }
        }
    }

    fn focus_previewed(self: &Rc<Self>, filename: &str) {
        self.select_only(filename);
        self.anchor.replace(Some(filename.to_string()));
        self.show_preview_for(filename);
    }

    fn open_previewed(self: &Rc<Self>) {
        let Some(filename) = self.preview_current.borrow().clone() else {
            return;
        };
        self.hide_preview();
        self.open_by_filenames(&[filename]);
    }

    fn install_actions(self: &Rc<Self>) {
        let group = gio::SimpleActionGroup::new();
        add_action(&group, self, "open", |view| view.open_selection());
        add_action(&group, self, "preview", |view| view.show_preview());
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

    fn show_item_menu(self: &Rc<Self>, x: f64, y: f64) {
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

    fn panel(&self) -> gtk::Box {
        self.menu_panel
            .borrow()
            .as_ref()
            .cloned()
            .expect("menu panel missing")
    }

    fn close_submenu(&self) {
        if let Some(submenu) = self.menu_submenu.borrow().as_ref() {
            submenu.set_visible(false);
            while let Some(child) = submenu.first_child() {
                submenu.remove(&child);
            }
        }
    }

    fn open_panel(self: &Rc<Self>, width: i32) {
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

    fn close_panel(self: &Rc<Self>) {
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

    fn menu_heading(&self, text: &str) {
        let panel = self.panel();
        self.menu_heading_in(&panel, text);
    }

    fn menu_heading_in(&self, container: &gtk::Box, text: &str) {
        let label = gtk::Label::new(Some(text));
        label.add_css_class("desk-menu-heading");
        label.set_xalign(0.0);
        container.append(&label);
    }

    fn menu_separator(&self) {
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

    fn show_properties(self: &Rc<Self>, x: f64, y: f64) {
        if self.selected_items().is_empty() {
            return;
        }
        self.menu_anchor.set((x, y));
        self.open_panel(300);
        self.menu_heading("Properties");
        self.append_properties(&self.panel());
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
            selection_padding: 8,
            name_max_chars: 24,
            name_ellipsis: NameEllipsis::End,
            show_labels: true,
            scale: 1,
        }
    }

    fn set_labels_hidden(&mut self, height: i32, padding: i32) {
        self.show_labels = false;
        self.label_height = 0;
        self.cell_h = self.icon_size + 6 + (self.icon_size / 8).max(8) * 2;
        let usable_h = (height - padding * 2).max(self.cell_h);
        self.rows = (usable_h / self.cell_h).max(1) as usize;
    }

    fn position(&self, column: usize, row: usize) -> (i32, i32) {
        (
            self.padding + column as i32 * self.cell_w,
            self.padding + row as i32 * self.cell_h,
        )
    }

    fn cell_for_index(&self, index: usize, alignment: CleanupAlignment) -> (usize, usize) {
        let capacity = (self.columns * self.rows).max(1);
        let page = index / capacity;
        let slot = index % capacity;
        let (column, row) = match alignment {
            CleanupAlignment::Top => (slot % self.columns, slot / self.columns),
            CleanupAlignment::Bottom => (slot % self.columns, self.rows - 1 - slot / self.columns),
            CleanupAlignment::Left => (slot / self.rows, slot % self.rows),
            CleanupAlignment::Right => (self.columns - 1 - slot / self.rows, slot % self.rows),
        };
        (column, page * self.rows + row)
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
    reserved: &HashSet<&str>,
    alignment: CleanupAlignment,
    previous: Option<&GridGeometry>,
    compact_page_zero: bool,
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
        if compact_page_zero
            && let Some(previous) = previous
            && cell.1 < previous.rows
            && cell.1 >= geometry.rows
        {
            continue;
        }
        if occupied.insert(cell) {
            assigned.insert(item.filename.clone(), cell);
        }
    }

    for (filename, position) in stored {
        if !reserved.contains(filename.as_str()) {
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
            let cell = geometry.cell_for_index(index, alignment);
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

fn make_icon_theme() -> gtk::IconTheme {
    let theme = gtk::IconTheme::new();
    let Some(display) = gdk::Display::default() else {
        return theme;
    };
    let display_theme = gtk::IconTheme::for_display(&display);
    let paths = display_theme.search_path();
    let path_refs: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    theme.set_search_path(&path_refs);
    theme.set_theme_name(Some(display_theme.theme_name().as_str()));
    theme
}

fn apply_icon_image(
    image: &gtk::Image,
    icon: &gio::Icon,
    size: i32,
    scale: i32,
    theme: &gtk::IconTheme,
) {
    let paintable = theme.lookup_by_gicon(
        icon,
        size,
        scale,
        gtk::TextDirection::None,
        gtk::IconLookupFlags::empty(),
    );
    image.set_paintable(Some(&paintable));
    image.set_pixel_size(size);
}

fn label_attributes(font_size: i32) -> pango::AttrList {
    let attributes = pango::AttrList::new();
    attributes.insert(pango::AttrSize::new(font_size * pango::SCALE));
    attributes
}

fn item_widget(
    item: &DesktopItem,
    geometry: &GridGeometry,
    icon_theme: &gtk::IconTheme,
    attributes: &pango::AttrList,
) -> ItemWidget {
    let image = gtk::Image::new();
    apply_icon_image(
        &image,
        &item.icon,
        geometry.icon_size,
        geometry.scale,
        icon_theme,
    );
    image.set_halign(Align::Center);
    image.set_valign(if geometry.show_labels {
        Align::End
    } else {
        Align::Center
    });

    let inner_width = (geometry.cell_w - geometry.selection_padding * 2).max(32);
    let char_width = ((geometry.font_size * 7) / 12).max(6);
    let line_chars = ((inner_width - 20) / char_width).max(4);
    let effective_max_chars = if geometry.name_max_chars > 0 {
        geometry.name_max_chars.min((line_chars * 2 - 4).max(8))
    } else {
        0
    };
    let display_name = shorten_display_name(
        &item.name,
        &item.filename,
        item.is_dir,
        item.content_type == "application/x-desktop",
        effective_max_chars,
        geometry.name_ellipsis,
    );
    let label = gtk::Label::new(Some(&display_name));
    label.add_css_class("desk-label");
    label.set_attributes(Some(attributes));
    label.set_wrap(true);
    label.set_wrap_mode(pango::WrapMode::WordChar);
    label.set_lines(2);
    label.set_ellipsize(pango::EllipsizeMode::None);
    label.set_justify(gtk::Justification::Center);
    label.set_halign(Align::Center);
    label.set_valign(Align::Start);
    label.set_max_width_chars(line_chars);
    label.set_size_request(inner_width - 10, geometry.label_height);
    label.set_visible(geometry.show_labels);

    let label_slot_size = (inner_width - 10, geometry.label_height);
    let label_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
    label_slot.set_size_request(label_slot_size.0, label_slot_size.1);
    label_slot.set_halign(Align::Center);
    label_slot.set_valign(Align::Start);
    label_slot.set_overflow(gtk::Overflow::Hidden);
    label_slot.set_visible(geometry.show_labels);
    label_slot.append(&label);

    let content = gtk::Box::new(gtk::Orientation::Vertical, 6);
    content.set_size_request(
        (geometry.cell_w - geometry.selection_padding * 2).max(32),
        (geometry.cell_h - geometry.selection_padding * 2).max(32),
    );
    content.set_halign(Align::Center);
    content.set_valign(Align::Start);
    content.append(&image);
    content.append(&label_slot);
    content.set_margin_start(geometry.selection_padding);
    content.set_margin_end(geometry.selection_padding);
    content.set_margin_top(geometry.selection_padding);
    content.set_margin_bottom(geometry.selection_padding);

    let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
    root.add_css_class("desk-item");
    root.set_size_request(geometry.cell_w, geometry.cell_h);
    root.set_halign(Align::Start);
    root.set_valign(Align::Start);
    root.append(&content);

    ItemWidget {
        root,
        image,
        label,
        label_slot,
        label_slot_size,
        labels_visible: geometry.show_labels,
        full_name: item.name.clone(),
        content_type: item.content_type.clone(),
        fingerprint: item_fingerprint(item, geometry),
        is_image: item.is_image,
        selected: Cell::new(false),
        thumbnail_applied: Cell::new(false),
    }
}

fn rename_editor_width(geometry: &GridGeometry) -> i32 {
    let inner = (geometry.cell_w - geometry.selection_padding * 2).max(24);
    (inner - 12).max(24).min(inner)
}

fn rename_editor_height(geometry: &GridGeometry, labels_visible: bool) -> i32 {
    if labels_visible {
        let max_height =
            (geometry.cell_h - geometry.selection_padding - geometry.icon_size - 10).max(24);
        (geometry.label_height.max(24) + 8).min(max_height)
    } else {
        (geometry.cell_h - geometry.selection_padding * 2).max(24)
    }
}

fn valid_new_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.chars().any(char::is_control)
}

fn shorten_display_name(
    display_name: &str,
    filename: &str,
    is_dir: bool,
    is_desktop: bool,
    max_chars: i32,
    ellipsis: NameEllipsis,
) -> String {
    if max_chars <= 0 {
        return display_name.to_string();
    }
    let (display_stem, suffix) = if is_dir || is_desktop {
        (display_name.to_string(), String::new())
    } else {
        let (_, file_suffix) = split_file_name(filename);
        if !file_suffix.is_empty() && display_name.ends_with(&file_suffix) {
            (
                display_name
                    .strip_suffix(&file_suffix)
                    .unwrap_or(display_name)
                    .to_string(),
                file_suffix,
            )
        } else {
            (display_name.to_string(), String::new())
        }
    };
    let limit = max_chars as usize;
    if display_name.chars().count() <= limit {
        return display_name.to_string();
    }
    let suffix_len = suffix.chars().count();
    let dots = 1;
    let marker = '…';
    let stem_budget = limit.saturating_sub(suffix_len + dots).max(1);
    let stem_chars: Vec<char> = display_stem.chars().collect();
    match ellipsis {
        NameEllipsis::End => {
            let shortened: String = stem_chars.iter().take(stem_budget).collect();
            let suffix = suffix.strip_prefix('.').unwrap_or(&suffix);
            format!("{shortened}{marker}{suffix}")
        }
        NameEllipsis::Middle => {
            let take = stem_budget.min(stem_chars.len());
            let left = take.div_ceil(2);
            let right = take.saturating_sub(left);
            let mut text = stem_chars.iter().take(left).collect::<String>();
            text.push(marker);
            if right > 0 {
                text.extend(stem_chars.iter().skip(stem_chars.len() - right));
            }
            format!("{text}{suffix}")
        }
    }
}

fn split_file_name(filename: &str) -> (String, String) {
    const COMPOUND: &[&str] = &[
        ".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst", ".tar.lz", ".tar.lz4",
    ];
    for suffix in COMPOUND {
        if filename.len() > suffix.len() && filename.ends_with(suffix) {
            let stem = &filename[..filename.len() - suffix.len()];
            return (stem.to_string(), (*suffix).to_string());
        }
    }
    if let Some((stem, suffix)) = filename.rsplit_once('.')
        && !stem.is_empty()
        && !suffix.is_empty()
    {
        return (stem.to_string(), format!(".{suffix}"));
    }
    (filename.to_string(), String::new())
}

fn item_fingerprint(item: &DesktopItem, geometry: &GridGeometry) -> ItemFingerprint {
    ItemFingerprint {
        is_dir: item.is_dir,
        is_image: item.is_image,
        size: item.size,
        modified: item.modified,
        modified_usec: item.modified_usec,
        icon_size: geometry.icon_size,
        font_size: geometry.font_size,
        cell_w: geometry.cell_w,
        cell_h: geometry.cell_h,
        selection_padding: geometry.selection_padding,
        name_max_chars: geometry.name_max_chars,
        name_ellipsis: geometry.name_ellipsis,
        show_labels: geometry.show_labels,
        scale: geometry.scale,
    }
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
    let (stem, _) = split_file_name(filename);
    (0, stem.chars().count())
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

fn preview_text_content(text: &str) -> String {
    let mut lines = text.lines();
    let mut content = lines
        .by_ref()
        .take(PREVIEW_TEXT_MAX_LINES)
        .collect::<Vec<_>>()
        .join("\n");
    let truncated = lines.next().is_some();
    if content.is_empty() {
        content = "(empty file)".to_string();
    }
    if truncated {
        content.push_str("\n\n[Preview truncated]");
    }
    content
}

fn is_pdf_preview(item: &DesktopItem) -> bool {
    !item.is_dir
        && matches!(
            item.content_type.as_str(),
            "application/pdf" | "application/x-pdf"
        )
}

fn is_text_preview(item: &DesktopItem) -> bool {
    if item.is_dir {
        return false;
    }
    let content_type = item.content_type.as_str();
    content_type.starts_with("text/")
        || gio::content_type_is_a(content_type, "text/plain")
        || matches!(
            content_type,
            "application/json"
                | "application/x-ndjson"
                | "application/xml"
                | "application/x-desktop"
                | "application/toml"
                | "application/yaml"
                | "application/x-yaml"
                | "application/javascript"
                | "application/x-shellscript"
        )
}

fn preview_metadata(item: &DesktopItem) -> String {
    let type_label = if item.is_dir {
        "Folder".to_string()
    } else {
        let description = gio::content_type_get_description(&item.content_type).to_string();
        if description.is_empty() {
            "File".to_string()
        } else {
            description
        }
    };
    let mut parts = vec![type_label];
    if !item.is_dir {
        parts.push(format_size(item.size));
    }
    let modified = format_time(item.modified);
    if modified != "-" {
        parts.push(modified);
    }
    parts.join(" · ")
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
    fn hiding_labels_reclaims_the_full_grid_height() {
        let mut geometry = GridGeometry::new(1920, 1172, 96, 12, 32);
        let rows_with_labels = geometry.rows;
        geometry.set_labels_hidden(1172, 32);
        assert!(!geometry.show_labels);
        assert_eq!(geometry.label_height, 0);
        assert_eq!(geometry.rows, 8);
        assert!(geometry.rows > rows_with_labels);
    }

    #[test]
    fn rename_editor_stays_inside_small_and_hidden_label_cells() {
        let mut geometry = GridGeometry::new(1920, 1172, 32, 12, 10);
        geometry.selection_padding = 8;
        let inner_width = geometry.cell_w - geometry.selection_padding * 2;
        assert!(rename_editor_width(&geometry) <= inner_width);
        assert!(
            rename_editor_height(&geometry, true)
                <= geometry.cell_h - geometry.selection_padding - geometry.icon_size - 6
        );

        let mut hidden = geometry;
        hidden.set_labels_hidden(1172, 10);
        let content_height = hidden.cell_h - hidden.selection_padding * 2;
        assert!(rename_editor_height(&hidden, false) <= content_height);

        let mut normal = GridGeometry::new(1920, 1172, 96, 12, 10);
        normal.selection_padding = 10;
        assert_eq!(rename_editor_width(&normal), 112);
        assert_eq!(rename_editor_height(&normal, true), 42);
    }

    fn test_item(name: &str) -> DesktopItem {
        DesktopItem {
            file: gio::File::for_path(format!("/tmp/{name}")),
            filename: name.to_string(),
            name: name.to_string(),
            sort_key: name.to_string(),
            content_type: "text/plain".to_string(),
            icon: gio::ThemedIcon::new("text-x-generic").upcast(),
            is_hidden: false,
            is_dir: false,
            size: 0,
            modified: 0,
            modified_usec: 0,
            thumbnail_path: None,
            thumbnail_valid: false,
            is_image: false,
        }
    }

    #[test]
    fn fingerprint_tracks_metadata_and_layout() {
        let item = test_item("a.txt");
        let geometry = GridGeometry::new(1920, 1172, 96, 12, 16);
        let base = item_fingerprint(&item, &geometry);

        let mut modified = item.clone();
        modified.modified = 1;
        assert_ne!(base, item_fingerprint(&modified, &geometry));

        let mut directory = item.clone();
        directory.is_dir = true;
        assert_ne!(base, item_fingerprint(&directory, &geometry));

        let mut resized = geometry;
        resized.icon_size += 1;
        assert_ne!(base, item_fingerprint(&item, &resized));
    }

    #[test]
    fn shrinking_the_grid_rehomes_page_one_overflow() {
        let items = vec![test_item("a.txt"), test_item("b.txt"), test_item("c.txt")];
        let mut previous = GridGeometry::new(1920, 1172, 96, 12, 32);
        previous.columns = 2;
        previous.rows = 3;
        let mut geometry = previous;
        geometry.rows = 2;
        let stored = HashMap::from([
            ("a.txt".to_string(), [0, 0]),
            ("b.txt".to_string(), [0, 1]),
            ("c.txt".to_string(), [0, 2]),
        ]);
        let (assignments, fixes) = compute_assignments(
            &items,
            &geometry,
            &stored,
            &HashSet::<&str>::new(),
            CleanupAlignment::Top,
            Some(&previous),
            true,
        );
        assert_eq!(assignments["a.txt"], (0, 0));
        assert_eq!(assignments["b.txt"], (0, 1));
        assert_eq!(assignments["c.txt"], (1, 0));
        assert_eq!(geometry.page_of(assignments["c.txt"].1), 0);
        assert_eq!(fixes, vec![("c.txt".to_string(), [1, 0])]);
    }

    #[test]
    fn rejects_unsafe_rename_input() {
        assert!(valid_new_name("notes.txt"));
        assert!(valid_new_name("with space.txt"));
        assert!(!valid_new_name(""));
        assert!(!valid_new_name("."));
        assert!(!valid_new_name(".."));
        assert!(!valid_new_name("../escape"));
        assert!(!valid_new_name("line\nbreak"));
        assert!(!valid_new_name("tab\tname"));
    }

    #[test]
    fn shortens_names_without_cutting_extensions() {
        assert_eq!(
            shorten_display_name(
                "abcdefghijklmnopqrstuvwxyz.txt",
                "abcdefghijklmnopqrstuvwxyz.txt",
                false,
                false,
                12,
                NameEllipsis::End,
            ),
            "abcdefg…txt"
        );
        assert_eq!(
            shorten_display_name(
                "abcdefghijklmnopqrstuvwxyz.txt",
                "abcdefghijklmnopqrstuvwxyz.txt",
                false,
                false,
                12,
                NameEllipsis::Middle,
            ),
            "abcd…xyz.txt"
        );
        assert_eq!(
            shorten_display_name(
                "archive.tar.gz",
                "archive.tar.gz",
                false,
                false,
                12,
                NameEllipsis::End,
            ),
            "arch…tar.gz"
        );
        assert_eq!(
            shorten_display_name(
                "short.txt",
                "short.txt",
                false,
                false,
                24,
                NameEllipsis::End
            ),
            "short.txt"
        );
        assert_eq!(
            shorten_display_name("short.txt", "short.txt", false, false, 0, NameEllipsis::End),
            "short.txt"
        );
    }

    #[test]
    fn split_file_name_recognises_compound_extensions() {
        assert_eq!(
            split_file_name("archive.tar.gz"),
            ("archive".to_string(), ".tar.gz".to_string())
        );
        assert_eq!(
            split_file_name(".hidden"),
            (".hidden".to_string(), String::new())
        );
        assert_eq!(
            split_file_name("notes.txt"),
            ("notes".to_string(), ".txt".to_string())
        );
    }

    #[test]
    fn cleanup_directions_fill_the_expected_cells() {
        let mut geometry = GridGeometry::new(1920, 1172, 96, 12, 16);
        geometry.columns = 2;
        geometry.rows = 2;
        assert_eq!(geometry.cell_for_index(0, CleanupAlignment::Top), (0, 0));
        assert_eq!(geometry.cell_for_index(1, CleanupAlignment::Top), (1, 0));
        assert_eq!(geometry.cell_for_index(2, CleanupAlignment::Top), (0, 1));
        assert_eq!(geometry.cell_for_index(0, CleanupAlignment::Bottom), (0, 1));
        assert_eq!(geometry.cell_for_index(1, CleanupAlignment::Bottom), (1, 1));
        assert_eq!(geometry.cell_for_index(2, CleanupAlignment::Bottom), (0, 0));
        assert_eq!(geometry.cell_for_index(0, CleanupAlignment::Left), (0, 0));
        assert_eq!(geometry.cell_for_index(1, CleanupAlignment::Left), (0, 1));
        assert_eq!(geometry.cell_for_index(2, CleanupAlignment::Left), (1, 0));
        assert_eq!(geometry.cell_for_index(0, CleanupAlignment::Right), (1, 0));
        assert_eq!(geometry.cell_for_index(1, CleanupAlignment::Right), (1, 1));
        assert_eq!(geometry.cell_for_index(2, CleanupAlignment::Right), (0, 0));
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

    #[test]
    fn preview_text_keeps_short_text_intact() {
        assert_eq!(preview_text_content("one\ntwo\nthree"), "one\ntwo\nthree");
        assert_eq!(preview_text_content(""), "(empty file)");
    }

    #[test]
    fn preview_text_caps_long_files_and_marks_the_cut() {
        let text = (0..PREVIEW_TEXT_MAX_LINES + 1)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let content = preview_text_content(&text);
        assert!(content.starts_with("line 0\n"));
        assert!(content.contains(&format!("line {}", PREVIEW_TEXT_MAX_LINES - 1)));
        assert!(!content.contains(&format!("line {PREVIEW_TEXT_MAX_LINES}\n")));
        assert!(content.ends_with("\n\n[Preview truncated]"));
    }
}
