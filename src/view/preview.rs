use std::rc::Rc;
use std::time::Duration;

use gtk::prelude::*;
use gtk::{Align, gdk, gio, glib, pango};
use gtk4_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

use super::item::apply_icon_image;
use super::{DesktopItem, DesktopView, PreviewWidgets, format_size, format_time};
use crate::thumbnails::{ThumbCallback, ThumbJob, ThumbKey};

const PREVIEW_IMAGE_SIZE: i32 = 1600;
const PREVIEW_DECODE_MAX: i32 = PREVIEW_IMAGE_SIZE;
const PREVIEW_TEXT_MAX_BYTES: u64 = 256 * 1024;
const PREVIEW_TEXT_MAX_LINES: usize = 2000;
const PDF_RENDER_TIMEOUT_SECONDS: u32 = 10;
const PREVIEW_CHROME_WIDTH: i32 = 24;
const PREVIEW_CHROME_HEIGHT: i32 = 160;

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

impl DesktopView {
    pub(super) fn show_preview(self: &Rc<Self>) {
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
        let (max_width, max_height) = {
            let settings = self.settings.borrow();
            (settings.preview_max_width, settings.preview_max_height)
        };
        let panel_width = (monitor_geometry.width() * 4 / 5).clamp(520, max_width);
        let panel_height = (monitor_geometry.height() * 4 / 5).clamp(360, max_height);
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

        let stage_scroll = gtk::ScrolledWindow::new();
        stage_scroll.set_has_frame(false);
        stage_scroll.set_policy(gtk::PolicyType::Never, gtk::PolicyType::Never);
        stage_scroll.set_propagate_natural_width(false);
        stage_scroll.set_propagate_natural_height(false);
        stage_scroll.set_hexpand(true);
        stage_scroll.set_vexpand(true);
        stage_scroll.set_size_request(
            (panel_width - PREVIEW_CHROME_WIDTH).max(1),
            (panel_height - PREVIEW_CHROME_HEIGHT).max(1),
        );
        stage_scroll.set_child(Some(&stack));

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

        stage.append(&stage_scroll);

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

    pub(super) fn cancel_pdf_render(&self) {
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

    pub(super) fn close_preview(&self) {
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
