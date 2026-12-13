use std::cell::Cell;
use std::collections::HashSet;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::prelude::*;
use gtk::{gdk, gio, glib};

use super::geometry::ordered_filenames;
use super::{
    DesktopView, FOLDER_HOVER_DELAY, FOLDER_PULSE_INTERVAL, FOLDER_PULSE_TICKS, drop_action,
    file_content_provider, offered_actions,
};
use crate::model::DesktopItem;

impl DesktopView {
    pub(super) fn install_drop_target(&self) {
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

    pub(super) fn attach_drag_source(&self, item: &DesktopItem, root: &gtk::Box) {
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

        let file_provider = file_content_provider(&files);
        let Some(icon) = self.drag_icon_paintable(filename) else {
            return Some(file_provider);
        };
        let icon_provider = gdk::ContentProvider::for_value(&icon.to_value());
        Some(gdk::ContentProvider::new_union(&[
            icon_provider,
            file_provider,
        ]))
    }

    fn drag_icon_paintable(&self, filename: &str) -> Option<gdk::Paintable> {
        self.widgets
            .borrow()
            .get(filename)
            .and_then(|widget| widget.image.paintable())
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

    pub(super) fn clear_folder_drop(&self) {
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
}
