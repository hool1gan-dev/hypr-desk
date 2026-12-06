use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, glib};

use super::DesktopView;

impl DesktopView {
    pub(super) fn install_input(self: &Rc<Self>) {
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

    pub(super) fn show_secondary_menu(self: &Rc<Self>, x: f64, y: f64) {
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

    pub(super) fn schedule_relayout(&self) {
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
}
